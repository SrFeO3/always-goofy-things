use super::*;
use clap::Parser;

/// Build a Config with the given `--only-tools` allow-list (empty = all tools).
fn cfg(only_tools: Vec<ToolName>) -> Config {
    Config {
        working_dir: ".".to_string(),
        llm_url: "http://localhost:11434/api/chat".to_string(),
        llm_model: "test-model".to_string(),
        llm_api_key: None,
        verbose_level: 1,
        pretty_level: 1,
        llm_rpm: 0,
        max_output_tokens: 32768,
        max_reasoning_empty_responses: 2,
        max_reasoning_llm_errors: 5,
        session_label: "default".to_string(),
        provider: None,
        provider_extras: Vec::new(),
        tool_result_format: ToolResultFormat::JsonString,
        output_file: None,
        max_reasoning_turns: 30,
        max_replan_attempts: 3,
        max_tool_result_bytes: 131072,
        max_bash_output_bytes: 4096,
        tool_timeout_secs: 30,
        db_type: None,
        db_url: None,
        db_auth_key: None,
        db_timeout: 30,
        db_max_bytes: 65536,
        config_path: None,
        no_config: false,
        no_log: false,
        kb_max_bytes: 65536,
        grant_file: crate::grant::Mask::parse("rwx-").unwrap(),
        grant_fs_delete: crate::grant::Mask::parse("----").unwrap(),
        grant_net: crate::grant::Mask::parse("n").unwrap(),
        grant_data: crate::grant::Mask::parse("r---").unwrap(),
        grant_kb: crate::grant::Mask::parse("rw--").unwrap(),
        grant_python: crate::grant::Mask::parse("rwx-").unwrap(),
        grant_git: crate::grant::Mask::parse("r---").unwrap(),
        grant_bash: crate::grant::Mask::parse("----").unwrap(),
        grant_dev: Vec::new(),
        git_available: false,
        only_tools,
        command: None,
    }
}

#[test]
fn dev_grant_masks_default_to_x_and_reject_other_letters() {
    let grant = DevGrant::parse("rust").expect("default dev grant");
    assert_eq!(grant.mask, crate::grant::Mask::parse("--x-").unwrap());
    assert!(DevGrant::parse("rust:--X-").is_ok());
    let err = DevGrant::parse("rust:rwx").unwrap_err();
    assert!(err.contains("uses only 'x'"), "{err}");
}

#[test]
fn git_tools_require_available_repo() {
    let mut config = cfg(vec![]);
    assert!(!config.is_tool_enabled("repo_status"));
    let msg = system_message(&config);
    assert!(!msg.content.contains("## 2-6."));

    config.git_available = true;
    assert!(config.is_tool_enabled("repo_status"));
    let msg = system_message(&config);
    assert!(msg.content.contains("## 2-6. Version Control"));

    let defs = crate::tools::get_tool_definitions(
        None,
        false,
        &crate::runtime::Policy::default(),
        |name| config.is_tool_enabled(name),
    );
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|def| def.get("function")?.get("name")?.as_str())
        .collect();
    for name in crate::tools_git::GIT_TOOL_NAMES {
        if crate::tools_git::GIT_WRITE_TOOL_NAMES.contains(name) {
            assert!(!names.contains(name), "{name} needs the write grant");
        } else {
            assert!(names.contains(name), "{name} must be advertised");
        }
    }

    // The local update tools appear once the git grant allows writes.
    let write_policy = crate::runtime::Policy {
        git: crate::grant::Mask::parse("rw--").unwrap(),
        ..Default::default()
    };
    let defs = crate::tools::get_tool_definitions(None, false, &write_policy, |_| true);
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|def| def.get("function")?.get("name")?.as_str())
        .collect();
    for name in crate::tools_git::GIT_WRITE_TOOL_NAMES {
        assert!(
            names.contains(name),
            "{name} must be advertised with the write grant"
        );
    }
}

#[test]
fn git_tools_are_hidden_without_a_repo() {
    let config = cfg(vec![]);
    let defs = crate::tools::get_tool_definitions(
        None,
        false,
        &crate::runtime::Policy::default(),
        |name| config.is_tool_enabled(name),
    );
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|def| def.get("function")?.get("name")?.as_str())
        .collect();
    for name in crate::tools_git::GIT_TOOL_NAMES {
        assert!(!names.contains(name), "{name} must stay hidden");
    }
}

#[test]
fn is_tool_enabled_all_tools_when_unset() {
    let config = cfg(vec![]);
    for name in [
        "list_directory",
        "read_file",
        "write_file",
        "str_replace_editor",
        "search_text",
        "replace_text",
        "fetch_web",
        "data_search",
        "data_schema",
        "calc",
        "move_file",
    ] {
        assert!(config.is_tool_enabled(name), "expected '{}' enabled", name);
    }
    // execute_bash is unavailable while the built-in allowlist is empty.
    assert!(!config.is_tool_enabled("execute_bash"));
    // delete_file is opt-in via --unsafe-grant-fs-delete.
    assert!(!config.is_tool_enabled("delete_file"));
}

#[test]
fn is_tool_enabled_allow_list() {
    let config = cfg(vec![ToolName::ReadFile, ToolName::ListDirectory]);
    assert!(config.is_tool_enabled("read_file"));
    assert!(config.is_tool_enabled("list_directory"));
    assert!(!config.is_tool_enabled("execute_bash"));
    assert!(!config.is_tool_enabled("write_file"));
    assert!(!config.is_tool_enabled("data_search"));
}

#[test]
fn only_tools_flag_parses_comma_list_and_repeats() {
    let config =
        Config::try_parse_from(["agt", "--only-tools", "read_file,list_directory"]).unwrap();
    assert_eq!(
        config.only_tools,
        vec![ToolName::ReadFile, ToolName::ListDirectory]
    );

    let config = Config::try_parse_from([
        "agt",
        "--only-tools",
        "read_file",
        "--only-tools",
        "execute_bash",
    ])
    .unwrap();
    assert_eq!(
        config.only_tools,
        vec![ToolName::ReadFile, ToolName::ExecuteBash]
    );
}

#[test]
fn only_tools_accepts_file_utility_names() {
    let config = Config::try_parse_from(["agt", "--only-tools", "stat_file,diff_files"]).unwrap();
    assert_eq!(
        config.only_tools,
        vec![ToolName::StatFile, ToolName::DiffFiles]
    );

    let config = Config::try_parse_from(["agt", "--only-tools", "delete_file,move_file"]).unwrap();
    assert_eq!(
        config.only_tools,
        vec![ToolName::DeleteFile, ToolName::MoveFile]
    );
}

#[test]
fn fs_delete_grant_defaults_to_none_and_parses() {
    let config = Config::try_parse_from(["agt"]).unwrap();
    assert_eq!(
        config.grant_fs_delete,
        crate::grant::Mask::parse("----").unwrap()
    );

    let config = Config::try_parse_from(["agt", "--unsafe-grant-fs-delete", "W"]).unwrap();
    assert_eq!(
        config.grant_fs_delete,
        crate::grant::Mask::parse("W").unwrap()
    );
}

#[test]
fn file_operations_section_lists_enabled_move_and_delete() {
    let enabled = |n: &str| matches!(n, "move_file" | "delete_file");
    let sections = base_system_sections(enabled, false).join("\n\n");
    assert!(
        sections.contains("## 2-2. File Operations (move_file, delete_file)"),
        "{sections}"
    );
    assert!(sections.contains("- move_file:"));
    assert!(sections.contains("- delete_file:"));
}

#[test]
fn only_tools_rejects_unknown_name() {
    let result = Config::try_parse_from(["agt", "--only-tools", "rm_rf"]);
    assert!(result.is_err(), "unknown tool name must fail at parse time");
}

#[test]
fn provider_extras_parses_and_enabled_check() {
    let config = Config::try_parse_from(["agt", "--provider-extras", "opencode"]).unwrap();
    assert!(config.provider_extra_enabled(ProviderExtra::Opencode));

    let config = Config::try_parse_from(["agt"]).unwrap();
    assert!(!config.provider_extra_enabled(ProviderExtra::Opencode));
}

#[test]
fn provider_extras_rejects_unknown_name() {
    let result = Config::try_parse_from(["agt", "--provider-extras", "magic"]);
    assert!(
        result.is_err(),
        "unknown provider extra must fail at parse time"
    );
}

#[test]
fn query_flag_rejected() {
    // Batch mode (`-q` / `--query`) was removed; the flags must be rejected
    // so a re-introduction regresses here instead of silently re-enabling it.
    assert!(
        Config::try_parse_from(["agt", "-q", "hello"]).is_err(),
        "-q must be rejected: batch mode was removed"
    );
    assert!(
        Config::try_parse_from(["agt", "--query", "hello"]).is_err(),
        "--query must be rejected: batch mode was removed"
    );
}

#[test]
fn license_subcommand_parses() {
    let config = Config::try_parse_from(["agt", "license"]).unwrap();
    assert!(matches!(config.command, Some(Command::License)));
}

#[test]
fn no_subcommand_by_default() {
    let config = Config::try_parse_from(["agt"]).unwrap();
    assert!(config.command.is_none());
}

#[test]
fn system_message_full_when_all_enabled() {
    let config = cfg(vec![]);
    let msg = system_message(&config);
    assert!(msg.content.contains("## 1. Workspace Context"));
    assert!(
        msg.content
            .contains("## 2. Tools (your interface to the workspace and the outside world)")
    );
    assert!(!msg.content.contains("## 2-1. Command Execution"));
    assert!(msg.content.contains(
        "## 2-2. File Operations (read_file, str_replace_editor, replace_text, write_file, move_file)"
    ));
    assert!(msg.content.contains("- move_file:"));
    assert!(
        !msg.content.contains("delete_file"),
        "delete_file must stay hidden until fs_delete is granted"
    );
    assert!(
        msg.content
            .contains("- str_replace_editor: Replace one exact string block; prefer it over write_file for partial edits.")
    );
    assert!(msg.content.contains("## 2-3. Information Retrieval (list_directory, search_text, json_query, text_inspect, stat_file, diff_files, fetch_web, data_search, data_schema"));
    #[cfg(feature = "kb")]
    {
        assert!(
            msg.content.contains("kb_search, kb_schema"),
            "KB read tools must appear in the retrieval section when the kb feature is on"
        );
        assert!(
            msg.content.contains("## 2-5. Knowledge Base (kb_*)"),
            "KB analysis playbook must appear when the kb feature is on"
        );
    }
    assert!(
        msg.content
            .contains("## 2-4. Deterministic Calculation (calc)")
    );
    assert!(
        msg.content
            .contains("verbatim copies of tool execution results"),
        "citation rule must be present when calc is enabled"
    );
    assert!(msg.content.contains("## 3. Response Style"));
}

#[test]
fn system_message_omits_disabled_tools() {
    let config = cfg(vec![
        ToolName::ReadFile,
        ToolName::ListDirectory,
        ToolName::SearchText,
    ]);
    let msg = system_message(&config);
    assert!(msg.content.contains("## 1. Workspace Context"));
    assert!(msg.content.contains("## 2. Tools"));
    assert!(msg.content.contains("## 2-2. File Operations (read_file)"));
    assert!(
        msg.content
            .contains("## 2-3. Information Retrieval (list_directory, search_text)")
    );
    assert!(msg.content.contains("## 3. Response Style"));
    assert!(!msg.content.contains("## 2-1."));
    assert!(!msg.content.contains("Command Execution"));
    assert!(!msg.content.contains("write_file"));
    assert!(!msg.content.contains("str_replace_editor"));
    assert!(!msg.content.contains("fetch_web"));
    assert!(!msg.content.contains("data_search"));
    assert!(!msg.content.contains("data_schema"));
    assert!(!msg.content.contains("## 2-5."));
    assert!(
        !msg.content.contains("calc"),
        "calc must be omitted when disabled"
    );
    assert!(
        !msg.content.contains("verbatim copies"),
        "citation rule must be omitted when calc is disabled"
    );
}

#[test]
fn system_message_lists_only_enabled_editors() {
    let config = cfg(vec![ToolName::WriteFile]);
    let msg = system_message(&config);
    assert!(
        msg.content.contains("## 2-2. File Operations (write_file)"),
        "write_file keeps its fixed section: {}",
        msg.content
    );
    assert!(
        msg.content.contains(
            "- write_file: Create a new file or fully replace an existing one; for new files and full rewrites only."
        ),
        "write_file rule must be listed: {}",
        msg.content
    );
    assert!(!msg.content.contains("## 2-1."));
    assert!(!msg.content.contains("## 2-3."));
    assert!(!msg.content.contains("read_file"));
    assert!(!msg.content.contains("str_replace_editor"));
}

#[test]
fn system_message_todo_task_keeps_fixed_number_and_narrows() {
    let config = cfg(vec![ToolName::ReadFile]);
    let msg = system_message_todo_task(&config, None);
    assert!(
        msg.content.contains("## 4. Todo Context (Task)"),
        "Todo section must keep its fixed number 4: {}",
        msg.content
    );
    assert!(msg.content.contains("Handover Report"));
    let narrowed = system_message_todo_task(&cfg(vec![]), Some(&["read_file"]));
    assert!(narrowed.content.contains("read_file"));
    assert!(!narrowed.content.contains("write_file"));
}

#[test]
fn system_message_todo_planner_is_read_only() {
    let config = cfg(vec![]);
    let msg = system_message_todo_planner(&config);
    assert!(msg.content.contains("## 4. Todo Context (Replan Planner)"));
    assert!(msg.content.contains("```todo-plan"));
    assert!(!msg.content.contains("write_file"));
    assert!(!msg.content.contains("execute_bash"));
}

#[test]
fn todo_system_messages_mention_handover_report() {
    let config = cfg(vec![]);
    let msg = system_message_todo_task(&config, None);
    assert!(
        msg.content.contains("Handover Report"),
        "todo task message must name the report contract: {}",
        msg.content
    );
}

#[cfg(feature = "kb")]
#[test]
fn system_message_kb_extract_forbids_self_declared_analyzed() {
    let config = cfg(vec![]);
    let msg = system_message_kb_extract(&config);
    assert!(msg.content.contains("## 4. KB Context (Extract"));
    assert!(msg.content.contains("NEVER set `analysis_status`"));
    assert!(msg.content.contains("Extraction Report"));
    assert!(!msg.content.contains("write_file"));
}

// ---------------------------------------------------------------------------
// session label validation
// ---------------------------------------------------------------------------

#[test]
fn session_label_accepts_allowed_characters() {
    for label in ["default", "a", "A-b_9", "0", "My_Session-01"] {
        assert!(validated_session_label(label).is_ok(), "{label}");
        let config = Config::try_parse_from(["agt", "-s", label]).unwrap();
        assert_eq!(config.session_label, label);
    }
}

#[test]
fn session_label_rejects_empty() {
    assert!(validated_session_label("").is_err());
    assert!(Config::try_parse_from(["agt", "-s", ""]).is_err());
}

#[test]
fn session_label_rejects_path_separators_and_dots() {
    // `.` and `/` are excluded, so no `..`-style traversal can reach the file name.
    for label in ["../x", "a/b", "a\\b", "..", ".", "a.b"] {
        assert!(validated_session_label(label).is_err(), "{label:?}");
        assert!(
            Config::try_parse_from(["agt", "-s", label]).is_err(),
            "{label:?} must fail at parse time"
        );
    }
}

#[test]
fn session_label_rejects_non_ascii_and_symbols() {
    for label in ["日本語", "a b", "a:b", "a@b", "a+b", "a*b"] {
        assert!(validated_session_label(label).is_err(), "{label:?}");
        assert!(
            Config::try_parse_from(["agt", "-s", label]).is_err(),
            "{label:?} must fail at parse time"
        );
    }
}

#[test]
fn session_label_length_bounds() {
    let max = "x".repeat(SESSION_LABEL_MAX_LEN);
    assert!(validated_session_label(&max).is_ok());
    assert!(Config::try_parse_from(["agt", "-s", max.as_str()]).is_ok());

    let too_long = "x".repeat(SESSION_LABEL_MAX_LEN + 1);
    assert!(validated_session_label(&too_long).is_err());
    assert!(Config::try_parse_from(["agt", "-s", too_long.as_str()]).is_err());
}
