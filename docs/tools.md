# Tools and Permissions

Every tool the LLM can call belongs to one **tool family**. A **grant** is the mask attached
to a family: it decides whether each tool in that family exists at all, and whether a call
needs your `y/N`. A tool that needs a denied position is hidden from the LLM and refuses to
execute.

## Masks

A mask has four positions in this order:

| | `r` | `w` | `x` | `n` |
| :-- | :-- | :-- | :-- | :-- |
| Capability | read | write | execute | network reach |
| Ask (`y/N`) | `r` | `w` | `x` | `n` |
| Automatic | `R` | `W` | `X` | `N` |

`-` in a position denies it; a tool that needs a denied position is hidden. A call may
need several positions; deny wins, then ask, then automatic.
`--unsafe-grant-<family> <MASK>` sets a family's grant: with `--unsafe-grant-file R---`,
reads run without asking, and `write_file` (`w`) and `calc` (`x`) are hidden.

Each family uses only the positions it can enforce. Writing anything else in a position
that the family does not use is a startup error (`the 'bash' grant uses only 'x'`).

The `-` characters are optional: `rwx` means `rwx-`, and `n` means `---n`. Each letter may
appear once; the order of the letters does not matter.

## Families and grants

**Default** is the mask in effect when you do not pass the option. **Used** lists the only
positions that family's mask may use; the rest must be `-`. A grant that allows no position
is shown as `(none)`.

| Family | Option | Default | Used | Risk when automatic |
| :-- | :-- | :-- | :-- | :-- |
| `file` | `--unsafe-grant-file` | `rwx-` | `r` `w` `x` | workspace files can be read out or overwritten; there is no delete tool |
| `net` | `--unsafe-grant-net` | `---n` | `n` | page content enters the conversation unnoticed; private and loopback hosts are rejected |
| `data` | `--unsafe-grant-data` | `r---` | `r` | whole tables can be pulled in; writes are rejected |
| `kb` | `--unsafe-grant-kb` | `rw--` | `r` `w` | knowledge can be added or silently annotated |
| `python` | `--unsafe-grant-python` | `rwx-` | `r` `w` `x` | code runs and, with `w`, can rewrite workspace files |
| `git` | `--unsafe-grant-git` | `r---` | `r` `w` | the index and branch can move; `hard` reset and hooks are not available |
| `bash` | `--unsafe-grant-bash` | `(none)` | `x` | allow-listed commands run with your full privileges; there is no sandbox |
| `dev` | `--unsafe-grant-dev` | `(none)` | `x` | every action you defined runs unanswered; the `argv` is not a sandbox |

`dev` differs from the rest: each `--unsafe-grant-dev <PROFILE[:MASK]>` adds a profile with
its own mask (default `--x-`), rather than one mask for the family. Both `bash` and `dev`
show `(none)` and are hidden until you opt in: `bash`'s default mask denies every position
(`----`), and `dev` has no profile until you name one.

## Tools

Each table below is one family: the tools it covers, and the position each tool needs.

### `file` family

| Tool | Needs | Does |
| :-- | :-- | :-- |
| `list_directory` | `r` | List files and directories; sorted and capped (continue with `next_offset`) |
| `read_file` | `r` | Read a file: text lines, images, audio, PDFs (`start`/`end` range) |
| `write_file` | `w` | Create a file or replace the whole file |
| `str_replace_editor` | `w` | Replace one exact string block (preferred for partial edits) |
| `replace_text` | `w` | `sed -i` across files: every regex match, line-local; `dry_run` supported |
| `search_text` | `r` | Regex search with globs, context lines, `invert`; respects `.gitignore` |
| `json_query` | `r` | Query JSON/NDJSON with jq syntax (path or inline input) |
| `text_inspect` | `r` | `head`/`tail`/`sort`/`uniq`/counts/`md5`/`sha256` without bash |
| `stat_file` | `r` | Type, size, mtime, mode, symlink target, text/binary/format hint |
| `diff_files` | `r` | Unified diff of two files (like `diff -u`) with added/deleted counts |
| `calc` | `x` | Deterministic arithmetic, unit/epoch conversion, decoding; accepts a list |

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

## Notes

- `json_query` and `text_inspect` never prompt: they are side-effect free, so a granted `r` runs them automatically. Denying `r` still hides them.
- `mini_python_interpreter` needs `x` to run. `r` mounts the workspace read-only, `w` mounts it writable (and implies `r`), and with neither the script has no filesystem at all. The default `rwx-` mounts it writable.
- The `repo_*` tools exist only inside a git worktree, and the five write tools additionally need `w`.
- `execute_bash` uses only `x`, and its default is `----`: the command's own reads, writes, and network use are not classified. The allowlist is what limits what may run, and it is empty today; when it is not, pass `--unsafe-grant-bash --x-` (or `--X-`).
- `execute_dev_command` reads only `x` from each profile's mask: the `argv` is fixed by you and the LLM only picks an action. Profiles: `rust`, `go`, `c`, plus `[dev_commands.<NAME>]` tables.
- `n` is network reach as one bit (no in/out split); currently only `net` reads it.
- `data_search` / `data_schema` need `--db-type`; the `kb_*` tools need a binary built with `--features kb`.
- `--only-tools` is a separate filter: a tool must be both listed there and permitted by its family's grant, otherwise it is hidden and refuses to execute.
