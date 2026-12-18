# Manual

Reference for options, configuration, permissions, and tools.

## Options and Settings

Options can be set via environment variables or command-line flags (flags take precedence).

| CLI Flag | Env Var | Description | Default |
| :--- | :--- | :--- | :--- |
| `-w, --working-dir <DIR>` | `WORKING_DIR` | Directory where AI tools operate. | `.` |
| `-u, --llm-url <URL>` | `LLM_URL` | LLM Chat API endpoint. | `http://localhost:11434/api/chat` |
| `-P, --llm-provider <PROVIDER>` | `LLM_PROVIDER` | LLM API provider (auto-detected from URL if not specified). | (auto) |
| `-m, --llm-model <MODEL>` | `LLM_MODEL` | LLM model name to use. | `gemma4:12b` |
| `-k, --llm-api-key [<KEY>]` | `LLM_API_KEY` | API key. Omit the value to be prompted (hidden); `-` reads stdin. Literal values are rejected (argv/history leak). | (none) |
| `-r, --llm-rpm <NUM>` | `LLM_RPM` | Maximum requests per minute for the LLM API. | `0` (unlimited) |
| `-T, --max-output-tokens <NUM>` | `MAX_OUTPUT_TOKENS` | Maximum output tokens per LLM request. | `65536` |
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

Grant options (`--unsafe-grant-*`) are runtime policy and are never stored in the config file. See [Grants and Permissions](#grants-and-permissions).

## Grants and Permissions

Every tool the LLM can call belongs to one **tool family**. A **grant** is the mask attached to a family: it decides whether each tool in that family exists at all, and whether a call needs your `y/N`. A tool that needs a denied position is hidden from the LLM and refuses to execute.

By default the agent asks `y/N` before executing a tool; a grant replaces that with a policy - convenient, and dangerous if you grant too much. Each mask covers four capabilities, ordered `r` `w` `x` `n` (read, write, execute, network reach):

| | `r` | `w` | `x` | `n` |
| :-- | :-- | :-- | :-- | :-- |
| Capability | read | write | execute | network reach |
| Ask (`y/N`) | `r` | `w` | `x` | `n` |
| Automatic | `R` | `W` | `X` | `N` |

`-` denies a capability; a tool that needs a denied capability is hidden. A call may need several capabilities; deny wins, then ask, then automatic. Lowercase and uppercase permit the same capability; only the case decides whether confirmation is required. Letters may be omitted (`-` is ignored): `rwx` is `rwx-`, and `n` is `---n`. Each letter may appear once; the order of the letters does not matter.

`--unsafe-grant-<family> <MASK>` sets a family's grant: with `--unsafe-grant-file R---`, reads run without asking, and `write_file` (`w`) and `calc` (`x`) are hidden.

Each family uses only the capabilities it can enforce. Writing anything else in a capability that the family does not use is a startup error (`the 'bash' grant uses only 'x'`).

Examples: `rwx-` asks for every file tool; `Rw--` runs reads automatically and still asks for writes; `RW--` runs reads and writes automatically; `---N` fetches web pages automatically. For the python grant, `R-X-` runs code automatically with a read-only workspace mount, and `--X-` runs it with no filesystem at all.

When something is automatic, startup prints `[Warning] no confirmation for: …`, and every change is logged. Bash has no sandbox and reads only `x`: the allowlist is what limits what may run.

### Families and grants

**Default** is the mask in effect when you do not pass the option. **Used** lists the only positions that family's mask may use; the rest must be `-`. A grant that allows no position is shown as `(none)`.

| Family | Option | Env Var | Default | Used | Risk when automatic |
| :-- | :-- | :-- | :-- | :-- | :-- |
| `file` | `--unsafe-grant-file <MASK>` | `AGT_GRANT_FILE` | `rwx-` | `r` `w` `x` | workspace files can be read out, overwritten, or moved |
| `fs_delete` | `--unsafe-grant-fs-delete <MASK>` | `AGT_GRANT_FS_DELETE` | `(none)` | `w` | workspace files can be deleted without confirmation; there is no undo |
| `net` | `--unsafe-grant-net <MASK>` | `AGT_GRANT_NET` | `---n` | `n` | page content enters the conversation unnoticed; private and loopback hosts are rejected |
| `data` | `--unsafe-grant-data <MASK>` | `AGT_GRANT_DATA` | `r---` | `r` | whole tables can be pulled in; writes are rejected |
| `kb` | `--unsafe-grant-kb <MASK>` | `AGT_GRANT_KB` | `rw--` | `r` `w` | knowledge can be added or silently annotated |
| `python` | `--unsafe-grant-python <MASK>` | `AGT_GRANT_PYTHON` | `rwx-` | `r` `w` `x` | code runs and, with `w`, can rewrite workspace files |
| `git` | `--unsafe-grant-git <MASK>` | `AGT_GRANT_GIT` | `r---` | `r` `w` | the index and branch can move; `hard` reset and hooks are not available |
| `bash` | `--unsafe-grant-bash <MASK>` | `AGT_GRANT_BASH` | `(none)` | `x` | allow-listed commands run with your full privileges; there is no sandbox |
| `dev` | `--unsafe-grant-dev <PROFILE[:MASK]>` | `AGT_GRANT_DEV` | `(none)` | `x` | every action you defined runs unanswered; the `argv` is not a sandbox |

`dev` differs from the rest: each `--unsafe-grant-dev <PROFILE[:MASK]>` adds a profile with its own mask (default `--x-`), rather than one mask for the family. `bash`, `fs_delete`, and `dev` show `(none)` and are hidden until you opt in: `bash` and `fs_delete` default to masks that deny every position (`----`), and `dev` has no profile until you name one.

## Tools

Each table below is one family: the tools it covers, and the position each tool needs.

### `file` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `list_directory` | `r` | List files and directories; sorted and capped (continue with `next_offset`) |
| `read_file` | `r` | Read a file: text lines, images, audio, PDFs (`start`/`end` range) |
| `write_file` | `w` | Create a file or replace the whole file |
| `str_replace_editor` | `w` | Replace one exact string block (preferred for partial edits) |
| `move_file` | `w` | Move or rename one regular file; destination must not exist and parent must exist |
| `replace_text` | `w` | `sed -i` across files: every regex match, line-local; `dry_run` supported |
| `search_text` | `r` | Regex search with globs, context lines, `invert`; respects `.gitignore` |
| `json_query` | `r` | Query JSON/NDJSON with jq syntax (path or inline input) |
| `text_inspect` | `r` | `head`/`tail`/`sort`/`uniq`/counts/`md5`/`sha256` without bash |
| `stat_file` | `r` | Type, size, mtime, mode, symlink target, text/binary/format hint |
| `diff_files` | `r` | Unified diff of two files (like `diff -u`) with added/deleted counts |
| `calc` | `x` | Deterministic arithmetic, unit/epoch conversion, decoding; accepts a list |

### `fs_delete` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `delete_file` | `w` | Delete one regular file; directories, symlinks, and non-regular files are rejected |

### `net` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `fetch_web` | `n` | Fetch a page and return LLM-friendly text |

### `data` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `data_schema` | `r` | List tables or describe one table's columns and samples |
| `data_search` | `r` | Read-only query against the connected database |

### `kb` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `kb_schema` | `r` | List tables, columns, views, and the full-text search rules |
| `kb_search` | `r` | Read-only query against the knowledge base (CSV rows) |
| `kb_read` | `r` | Read a document's units (paragraphs) in position order |
| `kb_insert` | `w` | Insert extracted knowledge atomically (each item needs evidence) |
| `kb_update` | `w` | Merge attributes or append annotations |

### `python` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `mini_python_interpreter` | `x` | Run one self-contained Python subset program in a sandbox |

### `git` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `repo_status` | `r` | Branch, upstream, ahead/behind, staged/unstaged/untracked paths |
| `repo_diff` | `r` | Diff: unstaged, staged, or between revisions; `patch`/`stat`/`name` |
| `repo_log` | `r` | Commits newest first; filter by rev range, path, message |
| `repo_show` | `r` | One commit's metadata and diff; merges show metadata only |
| `repo_list_branches` | `r` | Local branches, the current one marked |
| `repo_create_branch` | `w` | Create a local branch (optional switch at the current HEAD) |
| `repo_add` | `w` | Stage workspace-relative files |
| `repo_reset` | `w` | Move the branch and reset the index (`soft`/`mixed`) |
| `repo_restore` | `w` | Unstage paths |
| `repo_commit` | `w` | Commit the index as `[AI] <type>: <message>` |

### `bash` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `execute_bash` | `x` | Run a command matching the built-in allowlist (not registered while it is empty) |

### `dev` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `execute_dev_command` | `x` | Run one action of a granted dev profile (`--unsafe-grant-dev rust:--X-`) |

### Notes

- `json_query` and `text_inspect` never prompt: they are side-effect free, so a granted `r` runs them automatically. Denying `r` still hides them.
- `delete_file` is opt-in: its default `fs_delete` grant is `----` (`(none)`), and it needs `w` (e.g. `--unsafe-grant-fs-delete w`). `move_file` uses the `file` write grant.
- `mini_python_interpreter` needs `x` to run. `r` mounts the workspace read-only, `w` mounts it writable (and implies `r`), and with neither the script has no filesystem at all. The default `rwx-` mounts it writable.
- The `repo_*` tools exist only inside a git worktree, and the five write tools additionally need `w`.
- `execute_bash` uses only `x`, and its default is `----`: the command's own reads, writes, and network use are not classified. The allowlist is what limits what may run, and it is empty today; when it is not, pass `--unsafe-grant-bash --x-` (or `--X-`).
- `execute_dev_command` reads only `x` from each profile's mask: the `argv` is fixed by you and the LLM only picks an action. Profiles: `rust`, `go`, `c`, plus `[dev_commands.<NAME>]` tables.
- `n` is network reach as one bit (no in/out split); currently only `net` reads it.
- `data_search` / `data_schema` need `--db-type`; the `kb_*` tools need a binary built with `--features kb`.
- `.ssh`, `.env`, `.env.*`, and `.envrc` paths are excluded from all file, search, and git tools; `.git` paths are readable by read-only tools. `mini_python_interpreter` mounts the workspace without path filtering, and `execute_dev_command` / `execute_bash` run with host access, so these grants bypass path policy.
- `--only-tools` is a separate filter: a tool must be both listed there and permitted by its family's grant, otherwise it is hidden and refuses to execute.

## Development Commands (`execute_dev_command`)

Granting a profile gives the LLM one tool that runs only the commands you defined:

```bash
cargo run -- --unsafe-grant-dev rust:--X-
```

`PROFILE` is a built-in preset (`rust`, `go`, `c`) or a `[dev_commands.<PROFILE>]` table in the config file; the optional `:MASK` (default `--x-`) uses `x` to decide whether each call asks or runs automatically. The argv is fixed, so there is no shell, no extra options, and no globbing: the LLM only picks an `action` (plus a `target` for actions declared with `{target}`). `post_process` filters one output stream with `text_inspect`, `search_text`, or `json_query`.

```toml
[dev_commands.my-rust]
format = ["cargo", "fmt"]
lint = ["cargo", "clippy", "--all-targets"]
test = ["cargo", "test"]
test_target = ["cargo", "test", "{target}"]
```

Action names match `^[a-z][a-z0-9_]{0,31}$` (at most 32 per profile); argv is at most 64 elements of 256 bytes. `{target}` must be a whole element and appear at most once; the `target` value itself must be one argv element (no leading `-` or `/`, no `..`). Granting two profiles that define the same action name is a startup error. The tool runs whatever the argv points at (build scripts, tests), so register only commands you trust.

## Tool Restrictions (`--only-tools`)

Restricts which AI tools the LLM can use. When unset, all tools are enabled. When set (comma-separated or repeated), **only** the listed tools are enabled; disabled tools are hidden from the LLM and refuse to execute even if called.

`--only-tools` takes tool names from the tables under [Tools](#tools); each tool belongs to the grant of its family.

The `repo_*` tools are only available when the working directory is inside a git worktree; otherwise they are hidden and cannot be enabled. The update tools additionally require the git write grant (`--unsafe-grant-git` with `w`).

```bash
# Read-only exploration session
cargo run -- --only-tools read_file,list_directory,search_text
```

- `data_search` / `data_schema` additionally require `--db-type`.
- `execute_dev_command` additionally requires `--unsafe-grant-dev`.
- `kb_*` tools require a binary built with `--features kb`.
- Job runs need the workspace tools they use; disabling a used tool breaks the run.

## Config File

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

## State and Log Files

| Purpose | Linux / macOS (XDG) | Windows |
| :-- | :-- | :-- |
| Sessions, stats, archives, app log | `~/.local/state/always-goofy-things/` | `%LOCALAPPDATA%\always-goofy-things\state\` |
| Knowledge base | `~/.local/share/always-goofy-things/kb/` | `%LOCALAPPDATA%\always-goofy-things\data\kb\` |

- `sessions/<label>.last.jsonl` / `sessions/<label>.previous.jsonl` - conversation history
- `stats/<label>.<YYYYMMDD>.jsonl` - one LLM-call record per line, per day
- `archives/todo_<i>_<label>.<timestamp>.jsonl` - per-task todo session archives
- `logs/agent.<YYYYMMDD>.jsonl` - decisions and errors (tool approvals, dangerous flags, LLM/tool/config errors, panics). Conversation bodies and secrets are never written. `--no-log` disables it.
- The knowledge base is one library per workspace: `kb/kb-<sanitized-workdir>-<hash8>/`.

Retention is applied at startup: logs 30 days or 100 files, stats 90 days, archives 90 days or 200 files. Older files can simply be deleted.

## LLM Provider (`LLM_PROVIDER`)

Controls which provider-specific API format is used. If not set, the provider is auto-detected from LLM_URL.
- `openai` - OpenAI API format (Chat Completions). Endpoint: `/v1/chat/completions`
- `openai-responses` - OpenAI API format (Responses). Endpoint: `/v1/responses`
- `ollama` - Ollama API format. Endpoint: `/api/chat`
- `anthropic` - Anthropic-compatible API format. Endpoint: `/v1/messages` (gratuitously dissimilar). Signed `thinking` / `redacted_thinking` blocks are stored and replayed verbatim so multi-turn tool use keeps its reasoning (required by Claude Sonnet 5.5 and later). When calling the official API, the request also enables `thinking.block_binding.prefix_mismatch_behavior = "drop_block"` with the `thinking-binding-controls-2026-08-01` beta header, so a changed prefix (`system`, `tools`, or an earlier message) drops the affected reasoning instead of failing with `Invalid signature`.

Requests to `opencode.ai` (and subdomains) automatically include `x-opencode-session`, and requests to `commandcode.ai` (and subdomains) include `CommandCode-Session-Id`, both with the stable per-conversation session UUID (OpenCode Go uses it for routing and prompt caching; Command Code requires it per conversation).

## Tool Result Format (`TOOL_RESULT_FORMAT`)

Controls how tool results are structured when sent back to the LLM.
- `json_string` (default): escaped JSON string.
- `text`: plain text.
- `json_structured`: JSON object.

## Verbosity Levels (`VERBOSE_LEVEL`)

Controls how much LLM API traffic is displayed on the terminal.
- `0`: Silent - no conversation content is shown
- `1`: Metadata - only summary information (content length) is displayed
- `2`: Incremental - only newly appended messages are shown
- `3`: Full - the entire conversation is printed in detail, including raw tool call delta SSE lines
- `4`: Raw - same as Level 3, plus every raw SSE line from the response stream

## Pretty Levels (`PRETTY_LEVEL`)

Controls the visual styling and decorations applied to the terminal output.
- `0`: Plain - no colors or visual decorations
- `1`: Standard - colored text with structured sections and separators
