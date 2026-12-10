# Always-Goofy-Things

To demonstrate the core mechanics of iterative LLM function-calling, this lightweight, experimental CLI application showcases a lean and explicit workflow for AI-assisted software development and investigation beyond code. It interacts with LLMs to reason about tasks, executes system tools with user confirmation when needed, and processes long todo lists sequentially in an outer loop, spawning a fresh LLM instance for each task.

> [!CAUTION]
> **Experimental Implementation**: AI unpredictability and bugs may cause unexpected behavior.
> **Security Risk**: File, shell, and network access enabled. Flawed AI commands may cause system damage, data loss, or data exfiltration.
> **Billing Alert**: AI reasoning loops or oversized contexts can rapidly spike API costs. Monitor closely.

## Features
- **Tool-Augmented Iteration**: Automatically calls tools such as file I/O, search, JSON querying, bash execution, and web fetching.
- **Todo Outer Loop**: Sequentially processes long todo lists, spawning a fresh LLM session per task (static plan or AI-driven replan).
- **Open Standards & Safety**: Supports Ollama, OpenAI (Chat Completions / Responses), and Anthropic-compatible APIs with streaming reasoning; tool execution can choose between user confirmation and unsafe auto-approval.
- **Local KB (`--features kb`)**: an optional local document library you can search and analyze with the AI. See [docs/kb.md](docs/kb.md).

## Requirements
- **Rust**: Latest stable toolchain, plus a C compiler for the native dependencies (`aws-lc-sys`; `monty` via `psm`).
- **Backend**: Ollama, OpenAI (Chat Completions / Responses), or Anthropic-compatible API.
- **Execution Environment**: System tools and network capabilities required for tool execution, such as bash and web fetching.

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

## Options and Settings

Options can be set via environment variables or command-line flags (flags take precedence).
| CLI Flag | Env Var | Description | Default |
| :--- | :--- | :--- | :--- |
| `-w, --working-dir <DIR>` | `WORKING_DIR` | Directory where AI tools operate. | `.` |
| `-u, --llm-url <URL>` | `LLM_URL` | LLM Chat API endpoint. | `http://localhost:11434/api/chat` |
| `-P, --llm-provider <PROVIDER>` | `LLM_PROVIDER` | LLM API provider (auto-detected from URL if not specified). | (auto) |
| `--provider-extras <EXTRAS>` | `PROVIDER_EXTRAS` | Extra provider behaviors ("dialects") for gateways (comma-separated or repeated). `opencode` = OpenCode Go session header. | (none) |
| `-m, --llm-model <MODEL>` | `LLM_MODEL` | LLM model name to use. | `gemma4:12b` |
| `-k, --llm-api-key <KEY>` | `LLM_API_KEY` | API key for authentication. | (none) |
| `-r, --llm-rpm <NUM>` | `LLM_RPM` | Maximum requests per minute for the LLM API. | `0` (unlimited) |
| `-T, --max-output-tokens <NUM>` | `MAX_OUTPUT_TOKENS` | Maximum output tokens per LLM request. | `32768` |
| `-E, --max-reasoning-empty-responses <NUM>` | `MAX_REASONING_EMPTY_RESPONSES` | Stop after N consecutive empty LLM responses in the reasoning loop (`0` = unlimited). | `2` |
| `--max-reasoning-llm-errors <NUM>` | `MAX_REASONING_LLM_ERRORS` | Retry transient LLM connection/API errors with exponential backoff (1s→30s); stop after N consecutive failures (`0` = unlimited). | `5` |
| `--max-reasoning-turns <NUM>` | `MAX_REASONING_TURNS` | Max LLM calls per user message (`0` = unlimited). | `30` |
| `--max-replan-attempts <NUM>` | `MAX_REPLAN_ATTEMPTS` | Todo mode 2: stop after N consecutive replan rounds without reducing unchecked tasks (`0` = unlimited). | `3` |
| `--max-tool-result-bytes <NUM>` | `MAX_TOOL_RESULT_BYTES` | Maximum bytes per tool result (`read_file` content, `grep_search` output, `json_query` values, `text_inspect` head/tail/sort/uniq pages; `execute_bash` per stream: stdout/stderr each; git patches/bodies; `0` = unlimited). Most excess output keeps the tail; git patches, `json_query`, and `text_inspect` head/sort/uniq pages keep the head. `read_file` text is capped at a line boundary and larger non-text reads are rejected. `mini_python_interpreter` applies it to stdout+stderr combined. | `131072` |
| `--max-bash-output-bytes <NUM>` | `MAX_BASH_OUTPUT_BYTES` | Maximum visible bytes per stream (stdout/stderr each) returned by `execute_bash` (`0` = unlimited). Excess keeps the tail and is marked truncated. Capture is still bounded by `--max-tool-result-bytes`. | `4096` |
| `--tool-timeout-secs <NUM>` | `TOOL_TIMEOUT_SECS` | Wall-clock timeout in seconds for `execute_bash` / `grep_search` (`0` = unlimited). `json_query` is additionally bounded by its child CPU limit (min of 10s and this value). | `30` |
| `-R, --tool-result-format <FORMAT>` | `TOOL_RESULT_FORMAT` | How tool results are structured when sent to the LLM. | `json_string` |
| `--only-tools <NAMES>` | `ONLY_TOOLS` | Only these AI tools are enabled (comma-separated or repeated). Unset = all tools. Disabled tools are hidden from the LLM and refuse to execute. | (all) |
| `-v, --verbose-level <LEVEL>` | `VERBOSE_LEVEL` | LLM API traffic verbosity (`0`-`4`). | `1` |
| `-p, --pretty-level <LEVEL>` | `PRETTY_LEVEL` | UI decoration level (`0`-`1`). | `1` |
| `-s, --session-label <LABEL>` | `SESSION_LABEL` | Label for session persistence files (enables running multiple sessions). Allowed: ASCII letters, digits, `-` and `_` (1-64 bytes). | `default` |
| (none) | `SESSION_DATA_DIR` | Root directory where session, todo-archive and resource-statistics JSONL files are stored; overrides the platform app-data directory. | (platform default) |
| `-o, --output <FILE>` | `OUTPUT_FILE` | Write each turn's final LLM response to a file. | (none) |
| `--unsafe-reflex` | `UNSAFE_REFLEX_MODE` | Bypasses manual confirmation for tool-execution safety checkpoints. Never applies to `mini_python_interpreter` (it runs arbitrary code) or the `repo_*` git tools. | false |
| `--mini-python-auto-confirm <MODE>` | `MINI_PYTHON_AUTO_CONFIRM` | Auto-approve `mini_python_interpreter` without confirmation: `ro` = read-only workspace mount (writes fail inside the sandbox), `rw` = read-write workspace mount. `ask` (default) prompts `y/N`. Independent of `--unsafe-reflex`. | `ask` |
| `--git-auto-confirm <MODE>` | `GIT_AUTO_CONFIRM` | Auto-approve the read-only `repo_*` git tools: `ro` (default) or `ask`. `rw` is reserved for future write tools and is rejected at startup. Independent of `--unsafe-reflex`. | `ro` |
| `license` | (none) | Subcommand: print the third-party license notices bundled into this binary and exit. | (none) |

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

Available names: `list_directory`, `read_file`, `write_file`, `str_replace_editor`, `grep_search`, `json_query`, `text_inspect`, `execute_bash`, `fetch_web`, `data_search`, `data_schema`, `kb_search`, `kb_schema`, `kb_read`, `kb_insert`, `kb_update`, `calc`, `mini_python_interpreter`, `repo_status`, `repo_diff`, `repo_log`, `repo_show`, `repo_list_branches`.

The `repo_*` tools are only available when the working directory is inside a git worktree; otherwise they are hidden and cannot be enabled.

```bash
# Read-only exploration session
cargo run -- --only-tools read_file,list_directory,grep_search
```

- `data_search` / `data_schema` additionally require `--db-type`.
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
