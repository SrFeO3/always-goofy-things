# Always-Goofy-Things

To demonstrate the core mechanics of iterative LLM function-calling and explore fine-grained permission management, this lightweight, experimental CLI application offers a lean and explicit workflow for AI-assisted software development and research beyond code. It alternates LLM calls with local tool execution under user-set per-tool permissions (confirm or automatic), and processes long todo lists sequentially in an outer loop, spawning a fresh LLM session per task.

> [!CAUTION]
> **Experimental Implementation**: AI unpredictability and bugs may cause unexpected behavior.
> **Security Risk**: File, code execution, and network tools are available; automatic grants skip confirmation. Flawed AI tool calls may cause system damage, data loss, or data exfiltration.
> **Billing Alert**: AI reasoning loops or oversized contexts can rapidly spike API costs. Monitor closely.

## Features
- **Tool-Augmented Iteration**: Interleaves LLM calls with local computer operations; results feed back into the next call. Long work is split into a sequence of tasks, each in a fresh LLM session, and the LLM replans on its own between them to see it through.
- **Open Standards & Fine-Grained Safety**: Supports Ollama, OpenAI (Chat Completions / Responses), and Anthropic-compatible APIs with streaming reasoning; each tool grant accepts an `r`/`w`/`x`/`n` mask the user sets (deny, confirm, or automatic per capability). See [`--unsafe-grant-*`](docs/manual.md#grants-and-permissions) and the [autonomy demo](docs/unsafe-autonomy-demo.md).
- **Local KB (`--features kb`)**: an optional local document library you can search and analyze with the AI. See [docs/kb.md](docs/kb.md).

## Requirements

**Execution environment** (choose one):
- **Host**: Local CPU and filesystem for tool execution, plus network access as needed; to build: Rust (stable) and a C toolchain.
- **Container**: Docker, with a bundled toolchain; see [docs/unsafe-autonomy-demo.md](docs/unsafe-autonomy-demo.md) for the automatic-grant demo.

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

Other OpenAI-compatible gateways such as OpenRouter work the same way; `--llm-provider` selects the API format (OpenAI- or Anthropic-compatible), and [`--provider-extras`](docs/manual.md#provider-extras-provider_extras) adds extras like OpenCode Go.

Try one of these queries:
- "Who are you and what tools can you use?"
- "@src/main.rs, @Cargo.toml Explain the structure of these files."
- "Fetch RFC 9110 from the IETF website, extract the core changes regarding HTTP semantics compared to RFC 7230, and summarize them in 3 bullet points."

To enable more tools or skip per-call `y/N` prompts, see [Grants and Permissions](docs/manual.md#grants-and-permissions) and [Tool Restrictions](docs/manual.md#tool-restrictions---only-tools); automatic grants are powerful and dangerous. Try the [container demo](docs/unsafe-autonomy-demo.md) on a throwaway workspace.

## More Usage

### Other Startup Examples

With OpenCode Go:
```bash
export LLM_URL="https://opencode.ai/inference/go/openai/v1/chat/completions"
 export LLM_API_KEY="..."
cargo run -- --provider-extras opencode -m muse-ember-1.1-free
```

### Query Examples

#### Basic Queries
- "Translate this Rust project into Shakespearean English without breaking the code."
- "Fetch the latest versions of the rand and fastrand crates, create a simple CLI guessing game using each of them, and generate a comparison report on their APIs and performance."

#### Queries with Context Modifiers (Attaching Files)
- "@spec.md Build a CLI puzzle game in Rust based on this spec."
- "@diagram.png Explain the architecture shown in this image."
- "@@spec.pdf:12-15 Extract all error codes and recovery procedures defined in this section."

Prepend `@file` paths to attach files, or `@@file` to force text extraction (useful for PDFs on providers without native document support). Paths are relative to the working directory. Multiple files: `@a.txt, @b.txt`.

| Prefix | Behaviour |
|--------|-----------|
| `@` | Send files (text, images, audio, PDF). Non-text is base64-encoded. |
| `@@` | Converts PDF to Markdown; saved as `{file}_converted_for_llm.txt`. |
| `@@f:3-7` | Converts only pages 3-7 (1-based, inclusive; `@@f:3` = page 3). Saved as `{file}_converted_for_llm_p3-p7.txt`. |

Ollama requires `@@` for PDF (no native document support).

### Slash Commands (/)

Type `/` followed by a command name to execute built-in actions locally. Commands are processed by the CLI and are never sent to the LLM as queries.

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

### Todo Jobs (`/job`)

Use `/job run <todo.json>` for tasks too large for a single LLM context. Write a `todo.json` plan and run `/job run <todo.json> [--mode static|replan]`; each task runs in a fresh LLM context, verified mechanically. See [docs/todo-job.md](docs/todo-job.md) for the plan format and usage.

## Configuration

Defaults can be stored in `config.toml`; CLI flags and environment variables override it (`CLI > env > config > built-in default`). Use the config file for persistent defaults, and `/config` inside the app to view or change settings for the current run.

See [docs/manual.md](docs/manual.md) for all options, grants and permissions, tools, dev commands, provider options, config file and log locations. Run `cargo run -- --help` for a quick summary.
