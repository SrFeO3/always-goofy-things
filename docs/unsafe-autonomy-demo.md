# Unsafe Autonomy Demo (Dev Containers)

Self-contained Docker images with the agent binary and a Rust, Go, or C
toolchain, set up to show **unsafe autonomy** on a throwaway workspace: reads,
writes, and dev build/test run without `y/N`, so a flawed command can do real
damage. Network reads keep the default grant and still ask.

Images: `ghcr.io/srfeo3/always-goofy-things:rust-dev`, `:go-dev`, `:c-dev`.

> [!CAUTION]
> Automatic grants remove the confirmation gate. The agent can read, write, and
> build without asking. Run these containers only on a disposable workspace or
> machine, and do not mount sensitive directories.

## 1. Start a container and enter it

```bash
mkdir -p demo && cd demo
docker run -it --rm -u "$(id -u):$(id -g)" -v "$PWD:/work" \
  ghcr.io/srfeo3/always-goofy-things:rust-dev
# or: ...:go-dev   ...:c-dev
```

`-u`: write files in `/work` as yourself (the image runs as `app`, uid 1001).
Images set `HOME=/tmp`, a clean `PS1`, and `HISTCONTROL=ignoreboth`.

## 2. Set LLM env (inside the container)

```bash
export LLM_URL="https://opencode.ai/inference/go/openai/v1/chat/completions"
export LLM_MODEL="muse-ember-1.1-free"
 export LLM_API_KEY="..."   # leading space: kept out of history (HISTCONTROL=ignoreboth)
```

## 3. Run the agent (automatic grants)

`R` / `W` / `X` = automatic (no confirm). Reads/writes and dev build/test run
without prompts; `fetch_web` stays at the default `---n` and asks `y/N`.

```bash
always-goofy-things --provider-extras opencode \
  --unsafe-grant-file RW-- \
  --unsafe-grant-dev rust:--X-
# go: --unsafe-grant-dev go:--X-
# c:  --unsafe-grant-dev c:--X-
```

## 4. Example: make a tiny CLI puzzle game

Rust:
```
Create a tiny CLI number-guessing puzzle game in Rust using only std (single file).
Keep under ~100 lines. Run the build and test actions, then tell me how to run it.
```

Go:
```
Create a tiny CLI number-guessing puzzle game in Go (single main package, std only).
Keep under ~100 lines. Run the build and test actions, then tell me how to run it.
```

C:
```
Create a tiny CLI number-guessing puzzle game in C with a Makefile whose default
target builds ./game. Keep under ~120 lines. Run the build action, then tell me
how to run it.
```

## 5. Run the game

```bash
cargo run   # Rust
go run .    # Go
./game      # C
```

## Notes

- Build/test use fixed `execute_dev_command` argv: rust=`cargo`, go=`go`, c=`make`.
- `R` = automatic read, `W` = automatic write, `X` = automatic execution, `-` = denied/hidden.
- Editors (`nano`, `vi`) and other human-facing dev tools are bundled with the toolchain.
- Other families (net/python/git) keep defaults: `fetch_web` asks, python/git keep their masks. Hide one with e.g. `--unsafe-grant-python ----`.

## Image contents

Each image is a base image plus a few added commands (packages and binaries) and
the container user/shell defaults. Most of the added commands are for your own
manual development, not for the agent: the agent itself only needs its binary
and the toolchain it drives.

| image | base | distro | base tools | added commands |
| --- | --- | --- | --- | --- |
| `:latest` | `alpine:3.21` -> `scratch` | scratch | — (no shell) | agent, CA certs, `/etc/passwd` + `group`, `/home/app` |
| `:rust-dev` | `rust:1-slim-trixie` | Debian 13 | rustc, cargo, rustup, gcc (`cc`), libc6-dev, ca-certificates, bash | rustfmt, clippy, git, curl, make, pkgconf, cmake, nano, vim-tiny, agent, user `app` (1001), `/work`, HOME/PS1/HISTCONTROL |
| `:go-dev` | `golang:1-alpine` | Alpine | go, gofmt, ca-certificates, busybox (sh, vi) | bash, git, curl, gcc, musl-dev, make, pkgconf, nano, agent, user `app`, `/work`, HOME/PS1/HISTCONTROL |
| `:c-dev` | `debian:trixie-slim` | Debian 13 | bash, apt | build-essential (gcc/`cc`, g++, make, libc6-dev), ca-certificates, git, curl, pkgconf, cmake, nano, vim-tiny, agent, user `app`, `/work`, HOME/PS1/HISTCONTROL |
