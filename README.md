# Always-Goofy-Things

To demonstrate the core mechanics of iterative LLM function-calling, this lightweight, experimental CLI application offers a lean and explicit workflow for AI-assisted software development and research beyond code. It interacts with LLMs to reason about tasks, executes system tools under fine-grained, permissioned autonomy (confirm or automatic), and processes long todo lists sequentially in an outer loop, spawning a fresh LLM session per task.

> [!CAUTION]
> **Experimental Implementation**: AI unpredictability and bugs may cause unexpected behavior.
> **Security Risk**: File, shell, and network access enabled. Flawed AI commands may cause system damage, data loss, or data exfiltration.
> **Billing Alert**: AI reasoning loops or oversized contexts can rapidly spike API costs. Monitor closely.

## Features
- **Tool-Augmented Iteration**: Interleaves LLM calls with local computer operations; results feed back into the next call. Long work is split into a sequence of tasks, each in a fresh LLM session, and the LLM replans on its own between them to see it through.
- **Open Standards & User-Controlled Safety**: Supports Ollama, OpenAI (Chat Completions / Responses), and Anthropic-compatible APIs with streaming reasoning; each tool grant accepts an `r`/`w`/`x`/`n` mask the user sets (deny, confirm, or automatic per capability).
- **Local KB (`--features kb`)**: an optional local document library you can search and analyze with the AI. See [docs/kb.md](docs/kb.md).

## Requirements

**Execution environment** (choose one):
- **Host**: Rust (latest stable) and a C toolchain; system tools for tool execution (e.g., bash), with network access as needed.
- **Container**: Docker. The demo image bundles the toolchain and execution environment; the guide runs the agent with automatic grants on a disposable workspace. See [docs/unsafe-autonomy-demo.md](docs/unsafe-autonomy-demo.md).

**LLM API**: Ollama, OpenAI (Chat Completions / Responses), Anthropic-compatible, or OpenAI-compatible gateways such as OpenRouter, OpenCode Go, and Command Code.

## Quick Start

Default execution with Local Ollama + gemma4:12b
```bash
cargo run
# (GUI: cargo run --features gui)
```

Alternatively, with a cloud provider
```bash
export LLM_URL="https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
 export LLM_API_KEY="..."
cargo run -- -m gemini-3.5-flash-lite
```

Other OpenAI-compatible gateways such as OpenRouter work the same way; `--llm-provider` selects the API format (OpenAI- or Anthropic-compatible), `--provider-extras` adds extras like OpenCode Go.

Then type a query at the prompt:
- "Who are you and what tools can you use?"
- "Translate this Rust project into Shakespearean English without breaking the code."
- "@spec.md Build a CLI puzzle game in Rust based on this spec."

Instead of per-call `y/N`, you can opt into automatic grants; they are powerful and dangerous. A container is not required, but [docs/unsafe-autonomy-demo.md](docs/unsafe-autonomy-demo.md) is a self-contained demo.

## Options and Settings

Options can be set via environment variables or command-line flags (flags take precedence).
| CLI Flag | Env Var | Description | Default |
| :--- | :--- | :--- | :--- |
| `-w, --working-dir <DIR>` | `WORKING_DIR` | Directory where AI tools operate. | `.` |
| `-u, --llm-url <URL>` | `LLM_URL` | LLM Chat API endpoint. | `http://localhost:11434/api/chat` |
| `-P, --llm-provider <PROVIDER>` | `LLM_PROVIDER` | LLM API provider (auto-detected from URL if not specified). | (auto) |
| `--provider-extras <EXTRAS>` | `PROVIDER_EXTRAS` | Extra provider behaviors ("dialects") for gateways (comma-separated or repeated). `opencode` = OpenCode Go session header. | (none) |
| `-m, --llm-model <MODEL>` | `LLM_MODEL` | LLM model name to use. | `gemma4:12b` |
| `-k, --llm-api-key [<KEY>]` | `LLM_API_KEY` | API key. Omit the value to be prompted (hidden); `-` reads stdin. Literal values are rejected (argv/history leak). | (none) |
| `-r, --llm-rpm <NUM>` | `LLM_RPM` | Maximum requests per minute for the LLM API. | `0` (unlimited) |
| `-T, --max-output-tokens <NUM>` | `MAX_OUTPUT_TOKENS` | Maximum output tokens per LLM request. | `32768` |
| `-E, --max-reasoning-empty-responses <NUM>` | `MAX_REASONING_EMPTY_RESPONSES` | Stop after N consecutive empty LLM responses in the reasoning loop (`0` = unlimited). | `2` |
| `--max-reasoning-llm-errors <NUM>` | `MAX_REASONING_LLM_ERRORS` | Retry transient LLM connection/API errors with exponential backoff (1s -> 30s); stop after N consecutive failures (`0` = unlimited). | `5` |
| `--max-reasoning-turns <NUM>` | `MAX_REASONING_TURNS` | Max LLM calls per user message (`0` = unlimited). | `30` |
| `--max-replan-attempts <NUM>` | `MAX_REPLAN_ATTEMPTS` | Todo mode 2: stop after N consecutive replan rounds without reducing unchecked tasks (`0` = unlimited). | `3` |
| `--max-tool-result-bytes <NUM>` | `MAX_TOOL_RESULT_BYTES` | Maximum bytes per tool result (`read_file` content, `search_text`/`replace_text` output, `json_query` values, `text_inspect` head/tail/sort/uniq pages, `stat_file` entries, `diff_files` patches; `execute_bash` per stream: stdout/stderr each; git patches/bodies; `0` = unlimited). Most excess output keeps the tail; git patches, `diff_files` patches, `json_query`, `stat_file` entries, and `text_inspect` head/sort/uniq pages keep the head. `read_file` text is capped at a line boundary and larger non-text reads are rejected. `mini_python_interpreter` applies it to stdout+stderr combined. | `131072` |
| `--max-bash-output-bytes <NUM>` | `MAX_BASH_OUTPUT_BYTES` | Maximum visible bytes per stream (stdout/stderr each) returned by `execute_bash` (`0` = unlimited). Excess keeps the tail and is marked truncated. Capture is still bounded by `--max-tool-result-bytes`. | `4096` |
| `--tool-timeout-secs <NUM>` | `TOOL_TIMEOUT_SECS` | Wall-clock timeout in seconds for `execute_bash` / `search_text` (`0` = unlimited). `json_query` is additionally bounded by its child CPU limit (min of 10s and this value). | `30` |
| `-R, --tool-result-format <FORMAT>` | `TOOL_RESULT_FORMAT` | How tool results are structured when sent to the LLM. | `json_string` |
| `--only-tools <NAMES>` | `ONLY_TOOLS` | Only these AI tools are enabled (comma-separated or repeated). Unset = all tools. Disabled tools are hidden from the LLM and refuse to execute. | (all) |
| `-v, --verbose-level <LEVEL>` | `VERBOSE_LEVEL` | LLM API traffic verbosity (`0`-`4`). | `1` |
| `-p, --pretty-level <LEVEL>` | `PRETTY_LEVEL` | UI decoration level (`0`-`1`). | `1` |
| `-s, --session-label <LABEL>` | `SESSION_LABEL` | Label for session persistence files (enables running multiple sessions). Allowed: ASCII letters, digits, `-` and `_` (1-64 bytes). | `default` |
| `--config <PATH>` | `AGT_CONFIG` | Config file to load (default: platform config directory). A relative path is resolved against the initial working directory, before `-w` changes it. | (platform default) |
| `--no-config` | (none) | Ignore the config file entirely (built-in defaults, CLI and env only). Mutually exclusive with `--config`. | false |
| `--no-log` | `AGT_NO_LOG` | Disable the application log. | false |
| `-o, --output <FILE>` | `OUTPUT_FILE` | Write each turn's final LLM response to a file. | (none) |
| `license` | (none) | Subcommand: print the third-party license notices bundled into this binary and exit. | (none) |

**Grants** (`--unsafe-grant-*`; runtime policy, never stored in the config file):

| CLI Flag | Env Var | Description | Default |
| :--- | :--- | :--- | :--- |
| `--unsafe-grant-file <MASK>` | `AGT_GRANT_FILE` | Grant for `list_directory`, `read_file`, `write_file`, `str_replace_editor`, `replace_text`, `search_text`, `json_query`, `text_inspect`, `stat_file`, `diff_files`, `calc`. | `rwx-` |
| `--unsafe-grant-net <MASK>` | `AGT_GRANT_NET` | Grant for `fetch_web` (network reach). | `---n` |
| `--unsafe-grant-data <MASK>` | `AGT_GRANT_DATA` | Grant for `data_search` / `data_schema` (read-only). | `r---` |
| `--unsafe-grant-kb <MASK>` | `AGT_GRANT_KB` | Grant for `kb_search`, `kb_schema`, `kb_read`, `kb_insert`, `kb_update`. | `rw--` |
| `--unsafe-grant-python <MASK>` | `AGT_GRANT_PYTHON` | Grant for `mini_python_interpreter`; `r` mounts the workspace read-only, `w` writable (implies `r`), neither mounts nothing. | `rwx-` |
| `--unsafe-grant-git <MASK>` | `AGT_GRANT_GIT` | Grant for the local git tools: `repo_status`, `repo_diff`, `repo_log`, `repo_show`, `repo_list_branches` (read) and `repo_create_branch`, `repo_add`, `repo_reset`, `repo_restore`, `repo_commit` (write). Update tools exist only when `w` is granted. | `r---` |
| `--unsafe-grant-bash <MASK>` | `AGT_GRANT_BASH` | Grant for `execute_bash` (only `x` is read; hidden until granted). | `(none)` |
| `--unsafe-grant-dev <PROFILE[:MASK]>` | `AGT_GRANT_DEV` | Grant for development command profiles exposed through `execute_dev_command` (repeatable or comma-separated). Built-in profiles: `rust`, `go`, `c`. | `(none)` |

### Unsafe Autonomy

By default the agent asks `y/N` before executing a tool; a grant replaces that with a policy - convenient, and dangerous if you grant too much. Each mask covers four capabilities, ordered `r` `w` `x` `n` (read, write, execute, network reach):

| Character | Capability | Human confirmation |
| :-- | :-- | :-- |
| `-` | denied | - |
| `r` `w` `x` `n` | permitted | required |
| `R` `W` `X` `N` | permitted | not required (automatic) |

Lowercase and uppercase permit the same capability; only the case decides whether confirmation is required. A tool whose needed capability is denied is hidden. Letters may be omitted (`-` is ignored): `rwx` is `rwx-`, and `n` is `---n`.

Examples: `rwx-` asks for every file tool; `Rw--` runs reads automatically and still asks for
writes; `RW--` runs reads and writes automatically; `---N` fetches web pages automatically.
For the python grant, `R-X-` runs code automatically with a read-only workspace mount, and
`--X-` runs it with no filesystem at all.

When something is automatic, startup prints `[Warning] no confirmation for: …`, and every
change is logged. A family's grant uses only the letters it can enforce; any other letter is a startup error. Bash has no sandbox and reads only `x`: the allowlist is what limits what may run.

### Development Commands (`execute_dev_command`)

Granting a profile gives the LLM one tool that runs only the commands you defined:

```bash
cargo run -- --unsafe-grant-dev rust:--X-
```

`PROFILE` is a built-in preset (`rust`, `go`, `c`) or a `[dev_commands.<PROFILE>]` table in
the config file; the optional `:MASK` (default `--x-`) uses `x` to decide whether each call
asks or runs automatically. The argv is fixed, so there is no shell, no extra options, and
no globbing: the LLM only picks an `action` (plus a `target` for actions declared with
`{target}`). `post_process` filters one output stream with `text_inspect`, `search_text`,
or `json_query`.

```toml
[dev_commands.my-rust]
format = ["cargo", "fmt"]
lint = ["cargo", "clippy", "--all-targets"]
test = ["cargo", "test"]
test_target = ["cargo", "test", "{target}"]
```

Action names match `^[a-z][a-z0-9_]{0,31}$` (at most 32 per profile); argv is at most 64
elements of 256 bytes. `{target}` must be a whole element and appear at most once; the
`target` value itself must be one argv element (no leading `-` or `/`, no `..`). Granting
two profiles that define the same action name is a startup error. The tool runs whatever
the argv points at (build scripts, tests), so register only commands you trust.

### Config File

Options can also be given defaults in a TOML file. The file only fills options that were **not** set by the command line or the environment (`CLI > env > config > built-in default`).

- Linux / macOS: `~/.config/always-goofy-things/config.toml` (respects `XDG_CONFIG_HOME`)
- Windows: `%APPDATA%\always-goofy-things\config.toml`

```toml
schema_version = 1
[llm]
model = "gemini-3.5-flash-lite"
url = "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
[ui]
verbose-level = 2
[tools]
only-tools = ["read_file", "search_text"]
```

Secrets, the `--unsafe-grant-*` settings and per-run options (`-w`, `-o`, `--session-label`) cannot be stored there. Unknown keys and tables are warned about (except `[dev_commands.*]`); invalid values abort startup.

Unsafe autonomy can still be changed **for the current run** with `/config <grant> <MASK>` (e.g. `/config kb Rw--`, `/config file RWX-`); those changes are never written to the file and are logged to the application log.

Inside the app, `/config` lists the effective values with their origin (`cli` / `env` / `config`), `/config save <key> [<value>]` persists a setting, `/config unset <key>` removes one, `/config reset` reloads the file, and `/config path` prints the file in use. `--config <PATH>` (or `AGT_CONFIG`) selects another file; `--no-config` disables configuration.

### LLM Provider (`LLM_PROVIDER`)

Controls which provider-specific API format is used. If not set, the provider is auto-detected from LLM_URL.
- `openai` - OpenAI API format (Chat Completions). Endpoint: `/v1/chat/completions`
- `openai-responses` - OpenAI API format (Responses). Endpoint: `/v1/responses`
- `ollama` - Ollama API format. Endpoint: `/api/chat`
- `anthropic` - Anthropic-compatible API format. Endpoint: `/v1/messages` (gratuitously dissimilar). Signed `thinking` / `redacted_thinking` blocks are stored and replayed verbatim so multi-turn tool use keeps its reasoning (required by Claude Sonnet 5.5 and later). When calling the official API, the request also enables `thinking.block_binding.prefix_mismatch_behavior = "drop_block"` with the `thinking-binding-controls-2026-08-01` beta header, so a changed prefix (`system`, `tools`, or an earlier message) drops the affected reasoning instead of failing with `Invalid signature`.

### Provider Extras (`PROVIDER_EXTRAS`)

Extra provider behaviors ("dialects") for gateways and other non-major LLM providers, applied on top of the base provider format. Comma-separated or repeated.
- `opencode` - OpenCode Go: sends the `x-opencode-session` header with the stable per-conversation session UUID on every request.

### Tool Result Format (`TOOL_RESULT_FORMAT`)

Controls how tool results are structured when sent back to the LLM.
- `json_string` (default): escaped JSON string.
- `text`: plain text.
- `json_structured`: JSON object.

### Tool Restrictions (`--only-tools`)

Restricts which AI tools the LLM can use. When unset, all tools are enabled. When set (comma-separated or repeated), **only** the listed tools are enabled; disabled tools are hidden from the LLM and refuse to execute even if called.

`--only-tools` takes tool names. They are grouped below by the grant that controls them (the left column is the grant, not a tool):

| Grant | Tool names |
| :-- | :-- |
| `file` | `list_directory`, `read_file`, `write_file`, `str_replace_editor`, `replace_text`, `search_text`, `json_query`, `text_inspect`, `stat_file`, `diff_files`, `calc` |
| `net` | `fetch_web` |
| `data` | `data_search`, `data_schema` |
| `kb` | `kb_search`, `kb_schema`, `kb_read`, `kb_insert`, `kb_update` |
| `python` | `mini_python_interpreter` |
| `git` | `repo_status`, `repo_diff`, `repo_log`, `repo_show`, `repo_list_branches`, `repo_create_branch`, `repo_add`, `repo_reset`, `repo_restore`, `repo_commit` |
| `bash` | `execute_bash` |
| `dev` | `execute_dev_command` |

The `repo_*` tools are only available when the working directory is inside a git worktree; otherwise they are hidden and cannot be enabled. The update tools additionally require the git write grant (`--unsafe-grant-git` with `w`).

See [docs/tools.md](docs/tools.md) for every tool and the capability it needs.

```bash
# Read-only exploration session
cargo run -- --only-tools read_file,list_directory,search_text
```

- `data_search` / `data_schema` additionally require `--db-type`.
- `execute_dev_command` additionally requires `--unsafe-grant-dev`.
- `kb_*` tools require a binary built with `--features kb`.
- Job runs need the workspace tools they use; disabling a used tool breaks the run.

### Verbosity Levels (`VERBOSE_LEVEL`)

Controls how much LLM API traffic is displayed on the terminal.
- `0`: Silent - no conversation content is shown
- `1`: Metadata - only summary information (content length) is displayed
- `2`: Incremental - only newly appended messages are shown
- `3`: Full - the entire conversation is printed in detail, including raw tool call delta SSE lines
- `4`: Raw - same as Level 3, plus every raw SSE line from the response stream

### Pretty Levels (`PRETTY_LEVEL`)

Controls the visual styling and decorations applied to the terminal output.
- `0`: Plain - no colors or visual decorations
- `1`: Standard - colored text with structured sections and separators

## Configuration and Log Files

| Purpose | Linux / macOS (XDG) | Windows |
| :-- | :-- | :-- |
| Settings | `~/.config/always-goofy-things/config.toml` | `%APPDATA%\always-goofy-things\config.toml` |
| Sessions, stats, archives, app log | `~/.local/state/always-goofy-things/` | `%LOCALAPPDATA%\always-goofy-things\state\` |
| Knowledge base | `~/.local/share/always-goofy-things/kb/` | `%LOCALAPPDATA%\always-goofy-things\data\kb\` |

- `sessions/<label>.last.jsonl` / `sessions/<label>.previous.jsonl` - conversation history
- `stats/<label>.<YYYYMMDD>.jsonl` - one LLM-call record per line, per day
- `archives/todo_<i>_<label>.<timestamp>.jsonl` - per-task todo session archives
- `logs/agent.<YYYYMMDD>.jsonl` - decisions and errors (tool approvals, dangerous flags, LLM/tool/config errors, panics). Conversation bodies and secrets are never written. `--no-log` disables it.
- The knowledge base is one library per workspace: `kb/kb-<sanitized-workdir>-<hash8>/`.

Retention is applied at startup: logs 30 days or 100 files, stats 90 days, archives 90 days or 200 files. Older files can simply be deleted.

### Todo Jobs (`/job`)

Plan-and-Execute execution for long jobs, split into tasks. Write a `todo.json` plan and run `/job run <todo.json> [--mode static|replan]`; each task runs in a fresh LLM context, verified mechanically.

See [docs/todo-job.md](docs/todo-job.md) for the plan format and quick-start guides.

## Usage

### Interactive Mode

Default execution with Local Ollama + gemma4:12b. (A simple GUI is available as an optional feature for use without a terminal.)
```bash
cargo run
# (GUI: cargo run --features gui)
```

Alternatively, with OpenCode Go
```bash
export LLM_URL="https://opencode.ai/inference/go/openai/v1/chat/completions"
 export LLM_API_KEY="..."
cargo run -- --provider-extras opencode -m gemini-4-argon
```

Then type a query like "Who are you and what tools can you use?" (`Enter` sends it, `Ctrl+O` inserts a newline).

#### Basic Queries
- "Translate this Rust project into Shakespearean English without breaking the code."
- "Fetch RFC 9110 from the IETF website, extract the core changes regarding HTTP semantics compared to RFC 7230, and summarize them in 3 bullet points."
- "Fetch the latest versions of the rand and fastrand crates, create a simple CLI guessing game using each of them, and generate a comparison report on their APIs and performance."

#### Queries with Context Modifiers (Attaching Files)
- "@src/main.rs, @Cargo.toml Explain the structure of these files."
- "@diagram.png Explain the architecture shown in this image."
- "@@spec.pdf:12-15 Extract all error codes and recovery procedures defined in this section."

### Todo Jobs (`/job`)

Use `/job run <todo.json>` for tasks too large for a single LLM context.

See [docs/todo-job.md](docs/todo-job.md) for detailed usage instructions.

## Special Syntax in CLI Queries

### Context Modifiers: Attaching Files (`@`) and Text Extraction (`@@`)

Prepend `@file` paths to attach files, or `@@file` to force text extraction (useful for PDFs on providers without native document support). Paths are relative to the working directory. Multiple files: `@a.txt, @b.txt`.

| Prefix | Behaviour |
|--------|-----------|
| `@` | Send files (text, images, audio, PDF). Non-text is base64-encoded. |
| `@@` | Converts PDF to Markdown; saved as `{file}_converted_for_llm.txt`. |
| `@@f:3-7` | Converts only pages 3-7 (1-based, inclusive; `@@f:3` = page 3). Saved as `{file}_converted_for_llm_p3-p7.txt`. |

Ollama requires `@@` for PDF (no native document support).

### Slash Commands (/)

Type `/` followed by a command name to execute built-in actions locally. Commands are processed by the CLI and are never sent to the LLM as queries.*

| Command | Description |
| :--- | :--- |
| `/help`, `/h` | Display help text. |
| `/rewind <turn>` | Roll back conversation history to a specific turn. |
| `/history [-a]` | Show a summary of the conversation history. |
| `/model [name]` | Switch the active LLM on the fly. |
| `/config [k] [v]` | Show or change app configuration (no arg: list all, `-s`/`--short` for aliases). |
| `/restore [label]` | Restore the previous session, optionally for a specific label. |
| `/stats` | Show LLM resource usage (per-model and session totals). |
| `/exit`, `/quit`, `exit`, `quit` | Exit the application. |
