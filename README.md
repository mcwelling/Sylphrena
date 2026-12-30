# Syl ✨

**An honorspren for your codebase.**

Syl is a lightweight AI agent written in Rust. She spins up a sandboxed container via Podman, streams from Anthropic or your ChatGPT plan, and drops you into an interactive terminal REPL where the assistant can read, write, and execute code safely.

> *"I'm not a pet. I'm a honorspren. There's a difference."*

```
┌──────────────┐       ┌──────────────────┐  streaming  ┌──────────────────────────┐
│  You (REPL)  │ ───▶  │  syl  (Rust)     │ ◀═══════▶  │  Anthropic API           │
│              │ ◀───  │                  │     SSE     │  or ChatGPT plan         │
└──────────────┘       └────────┬─────────┘             └──────────────────────────┘
                                │ tool calls
                                ▼
                       ┌──────────────────┐
                       │  Podman Container │
                       │  (Ubuntu, 2 GB)  │
                       │  /workspace      │
                       └──────────────────┘
```

## Prerequisites

| | macOS | Linux |
|---|---|---|
| **Rust + Cargo** | [rustup.rs](https://rustup.rs) | [rustup.rs](https://rustup.rs) |
| **Podman** | `brew install podman && podman machine init --memory 8192 --cpus 8 && podman machine start` | `sudo apt install podman` |
| **Git** | pre-installed | pre-installed |

Set `ANTHROPIC_API_KEY` for Anthropic (default), or [sign in with ChatGPT](#use-your-chatgpt-plan).

## Quick Start

```bash
# 1. Check deps, build, and install the syl command
./setup.sh

# 2. Export your API key if setup.sh didn't add it
export ANTHROPIC_API_KEY="sk-ant-..."

# 3. Run from your project directory
syl
```

On first run Syl builds its image: Urithiru's Debian base (trixie-slim, with packages from a pinned archive snapshot) plus Syl's tools. The image is tagged `syl-agent-ready:<hash>`, a hash of what went into it, so later starts reuse it and a change to the tool list builds a new one. Available models are fetched from the selected provider on every startup — the picker is always current.

If your project has a `.devcontainer/devcontainer.json`, Syl uses it: its image or Dockerfile, Features, environment and lifecycle commands. Anything in it that runs scripts is shown in Syl's trust prompt first, alongside the project's hooks and MCP servers.

Languages your project declares, in `mise.toml`, `.tool-versions`, `.nvmrc`, `.python-version` or `go.mod`, are installed with mise into a volume every project shares (`urithiru-mise`), so the agent finds the right Node, Python or Go without anything being baked into the image. A second project asking for the same version installs nothing. Rust stays with rustup, which reads `rust-toolchain.toml`.

## Use your ChatGPT plan

With an [eligible ChatGPT account](https://developers.openai.com/siwc/token-sharing-open-source), run the following from the checkout. Skip installation if you already built this version.

```bash
export SYL_PROVIDER=chatgpt
./setup.sh
syl login chatgpt
syl auth-status chatgpt
syl
```

Approve Sylphrena in your browser once. The terminal, `syl -p "prompt"` and `syl acp` use the same saved sign-in. For a single invocation use `syl --provider chatgpt` or `syl acp --provider chatgpt`. CLI selection overrides `SYL_PROVIDER`. Without either, Syl uses Anthropic. A project cannot switch providers through its config. Resuming a conversation sends its retained history to the provider you select.

Syl selects the first visible model unless you specify one. Use `/model` to pick another. The subscription covers eligible calls including compaction, reviewers and subagents. Plan limits apply. Manage usage in ChatGPT settings. Syl never automatically falls back to paid API calls. Anthropic token budgets and rate cap flags do not control ChatGPT requests.

Syl supports one ChatGPT registration per user. It reuses the host and registration from the smoke test when present. The renewable grant is stored in a private file (`~/.config/syl/chatgpt.json`, mode 0600) and refreshed automatically. Keep that file private and outside project mounts. Run `syl logout chatgpt` to revoke the renewable session and clear local tokens. The host and registration IDs remain for future sign-ins.

### ChatGPT subscription smoke test

With Podman running, run `cargo run --locked --bin syl -- chatgpt-poc` from this checkout.
Approve Sylphrena in the browser within five minutes. This uses two inference requests
on an eligible [ChatGPT plan](https://developers.openai.com/siwc/token-sharing-open-source).
There is no API-key fallback.

Syl selects the first visible model, requests one argument-free `syl.sandbox_pwd` call,
runs the fixed command `pwd` via Syl’s existing `run_bash` in a temporary Podman project,
and returns the result to the model. Success requires a completed stream containing
`/workspace`. The current repository is not mounted. No prompt or shell input is accepted.

The smoke test shares the registration, opens the browser each time and discards its own tokens.
Use `syl login chatgpt` to save a renewable session.

For a real sandbox test with simulated model responses and no account usage, run
`cargo test --bin syl chatgpt_poc -- --include-ignored`.

## CLI Options

| Flag | Default | Description |
|---|---|---|
| `--provider <name>` | `anthropic` | Select `anthropic` or `chatgpt` |
| `--model <name>` | Provider default | Starting model (switch live with `/model`) |
| `--rate-limit <n>` | none | A tokens-per-minute cap below the API's own limits (Syl follows those from the API's response headers either way) |
| `--timeout <secs>` | `120` | Request timeout (ChatGPT uses connect and read-idle timeouts) |
| `--thinking <n>` | — | Extended thinking token budget. On adaptive-thinking models (Opus 4.7+, all 5.x models, including the default) the budget is ignored and Syl streams summarized thinking instead |
| `--image <mode>` | `auto` | `kitty` / `iterm2` / `sixel` / `symbols` |
| `--continue`, `-c` | — | Continue the most recent session that has messages |
| `--resume [id]` | — | Resume a session by id, id prefix, number from `/sessions`, or name (the most recent without one) |
| `--fresh` | — | Nuke the container and start clean (refused while another session on the project is using it) |
| `--no-memory` | — | Load no memories and offer no memory tools |
| `--no-banner` | — | Skip the startup portrait |
| `--light` | — | Light terminal colour theme |
| `--help` | — | Show this help |

**Environment overrides:** `SYL_MODEL`, `SYL_RATE_LIMIT`, `SYL_THEME`, `SYL_IMAGE`

**Per-project config** (lowest priority): `.syl/config.toml`
```toml
model      = "claude-sonnet-4-6"
image      = "kitty"
# memory   = false     # no memories and no memory tools here

# Ask before some tool calls (optional; the last matching rule wins)
[[permission]]
tool = "run_bash"
pattern = "git push*"
action = "ask"          # allow | ask | deny

# Let a cheap model approve "ask" calls; if it doesn't, you're asked (optional)
[reviewer]
model = "claude-haiku-4-5"

# Container limits (optional). The default memory, "auto", is three quarters
# of podman's (its VM's, on macOS); builds get as many parallel jobs as fit
[container]
memory = "4g"
cpus = "2"
# network = "none"
# engine = "docker"   # podman, docker or auto (default: whichever is running)
# user = "host"       # auto (default: you on rootful Docker on Linux, else root), root or host
# packages = ["libpq-dev", "protobuf-compiler"]   # Debian packages, one image layer
#   (a urithiru.toml at the project root, `packages = [...]`, is read too:
#   it's the harness-neutral place other tools use)

# MCP servers (optional; tools appear as <name>__<tool>). Stdio servers run in
# the container. `host = true` and remote `url` servers are only honoured in
# ~/.syl/config.toml, since a project's config comes with the project. A
# project's hooks and servers run only once you trust them (Syl asks).
[[mcp]]
name = "github"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = "..." }

# Hooks (optional; run in the container with the event as JSON on stdin;
# a failing pre_tool hook blocks the call)
[[hook]]
event = "pre_tool"
tool = "run_bash"
command = "./scripts/check-command.sh"

# Context compaction (optional)
context_window      = 1000000  # override the model's window, in tokens
compact_buffer      = 0.15     # compact when within 15% of the window
compact_keep_tokens = 40000    # recent history kept verbatim
```

Priority: **CLI flag > environment variable > `.syl/config.toml` > default**

## Slash Commands

| Command | Description |
|---|---|
| `/model [name]` | Interactive picker (↑↓ / jk + Enter), or direct: `/model sonnet` |
| `/status` | Model, timeout, rate limit, token counts, cost |
| `/tools` | The last turn's tool calls in full: output and diffs |
| `/undo` | Put files back as they were before the last turn that changed them (also Ctrl+Z) |
| `/checkpoints`, `/restore <n>` | List checkpoints, or go back to one |
| `/receipts [n]` | What the last turns edited, ran, fetched and were allowed |
| `/plan`, `/build` | Plan mode (Syl can't change files) or build mode; Shift+Tab toggles |
| `/sessions` | List saved sessions (`*` marks the current one) |
| `/resume <n\|id\|name>` | Switch to a saved session |
| `/history` | Prompts in this session, numbered for `/fork` |
| `/fork [n]` | Continue in a copy of this session, from just before prompt *n* |
| `/name <name>` | Name this session |
| `/memory [key]` | List memories or show one |
| `/memory edit <key>`, `delete <key>`, `undo [key]` | Change a memory in `$EDITOR`, delete it, or put back the last change |
| `/memory trust` | Review memories that came with the project before Syl uses them |
| `/memory on`, `off`, `stats` | Use memory or not; see which memories get opened |
| `/search <words>` | Search what you and Syl said in past sessions here |
| `/workflow [name]` | List pipelines or run one |
| `/log` | Last 20 lines of `.syl/syl.log` |
| `/clear` | Start a new session (container is preserved; the old one stays in `/sessions`) |
| `/help` | Show all commands |
| `/exit` / `/quit` | Shut down Syl and remove the container |

## Tools

Syl has these built-in tools. Commands and file changes run inside the container:

| Tool | Description |
|---|---|
| `run_bash` | Execute shell commands (long output is saved to a file the model can page) |
| `read_file` | Read numbered lines of a file, in windows |
| `edit_file` | Exact string replacement (must be unique unless `replace_all`); shows a diff |
| `write_file` | Create or replace a file; shows a diff |
| `grep` | Search contents with ripgrep (or grep in older images) |
| `glob` | Find files by pattern, e.g. `src/**/*.rs` |
| `ls` | List a directory |
| `memory_read` / `memory_write` / `memory_edit` / `memory_delete` | Notes kept across sessions, in `.syl/memory/*.md` |
| `session_search` | Search what was said in past sessions on this project |
| `workflow_write` / `workflow_delete` | Create or remove named workflow pipelines |
| `task` | Start a subagent in a fresh context: `explore` (read-only search), `general`, `fetch`, or your own. Several run in parallel |
| `dispatch_agent` | Fetch a URL and process it with the `fetch` subagent (Haiku) |
| `show_image` | Render an image in the terminal |
| `env_show` | What the container has: image, packages, runtimes, tools added this session |
| `env_check` | Run a build or test command and say whether a failure is the environment's (a missing command, header, library or runtime) or the code's, with the `env_add` that would fix it. Held to `run_bash`'s permission rules |
| `env_add` | Install a missing tool (from mise's registry) or Debian package into the container now, and propose the change to `mise.toml` or `urithiru.toml` that would keep it. Syl shows you the diff; your files aren't changed |

Read-only calls (`read_file`, `grep`, `glob`, `ls`, `memory_read`, `session_search`) made together run in parallel.

In the terminal, your messages sit on the right and Syl's replies on the left, and the conversation scrolls back in your terminal's own scrollback. Tool calls show on a single line under the status bar that each call overwrites (`✓ edit_file › src/main.rs  +3 -1`), so they don't crowd the conversation. `/tools` shows the last turn's calls in full, with output and diffs.

**Project instructions:** `AGENTS.md` (or `CLAUDE.md` where there is no `AGENTS.md`) in the project and every directory above it is loaded into the system prompt when a conversation starts; the project's own file comes last.

**Images:** name an image in a prompt (`@screenshot.png`, or drag a file into the terminal) and it is sent with the prompt. PNG, JPEG, GIF and WebP, up to 3.75 MB each and 15 MB per prompt.

**Skills and commands:** `SKILL.md` skills in `.syl/skills/`, `.agents/skills/` or `~/.syl/skills/` are listed to Syl, who loads one when a task calls for it (`/skill:name` loads one yourself). Markdown files in `.syl/commands/` (or `~/.syl/commands/`) become slash commands: `/review error handling` sends `review.md` with `$ARGUMENTS` filled in.

**Subagents:** `task` runs a subagent in a child session: it sees only the prompt Syl writes for it, works in the same container under the same permission rules, and only its reply comes back, which keeps long searches out of the main context. Define your own in `.syl/agents/` (or `~/.syl/agents/`):
```markdown
---
description: Reviews a diff for error handling.
model: claude-haiku-5-5        # optional; default: the current model
tools: read_file, grep, glob   # optional; default: every tool
max_requests: 20               # optional; default 25
token_budget: 200000           # optional; default 400000 (cache reads not counted)
---
You review diffs for error handling. Report each problem with path:line.
```
Subagents can't start subagents. Their tool calls show on the ticker as `↳ name › ...`, and their questions to you come up like any other.

**Recipes:** workflows can take parameters (`params: version` front matter, `{{version}}` in steps), retry a command (`(retry 2)`), and hand a step to Syl (`- Changelog: ask: update CHANGELOG.md for {{version}}`). Run one with `/workflow release 1.4.0` (quote a value with spaces: `message="fix the build"`). Ctrl+C stops a running step.

**Steering:** while Syl works, type on the bottom line and press Enter. The message reaches the model after the tool calls running now, together with their results. If the turn ends first, it becomes the next prompt. Ctrl+C cancels the turn; at the prompt it clears the line (Ctrl+D or `/exit` quits).

## Common Patterns

```bash
syl                          # standard session
syl --thinking 8000          # show Claude's thinking as it streams
syl -p "run the tests and fix what fails"   # one turn, no UI; the answer goes to stdout
syl -p "summarise the diff" --output json   # every event as a JSON line, for scripts
syl acp                      # an Agent Client Protocol agent, for Zed or Bondsmith
syl --continue               # continue the most recent session
syl --resume 20261122-1530   # resume a particular one
syl --fresh                  # clean slate (new container)
syl --no-banner --model claude-haiku-4-5   # quick, lightweight session
```

**Switch models mid-session:**
```
/model              → interactive picker with all API-available models
/model sonnet       → switch by substring (id or display name)
/model claude-opus-4-7-20260601   → use any raw model ID directly
```

**Workflows** — define multi-step pipelines in `.syl/workflows/`:
```markdown
# Ship
Test and push to origin.

- Run tests: `cargo test`
- Stage: `git add -A`
- Commit: `git commit -m "chore: release"`
- Push: `git push`
```
Run with `/workflow ship`.

**Persistent memory** — Syl keeps notes across sessions as Markdown files, one fact each: the project's in `.syl/memory/`, and your own, for every project, in `~/.syl/memory/`.
- A few memories load in full at the start of a conversation. Once they grow past about 2,000 tokens, Syl gets pinned ones in full and one line for each of the others, and opens those she needs.
- Every change she makes is shown as a diff, and `/memory undo` puts it back.
- Memories Syl didn't write here, such as ones that came with a cloned repository, aren't used until you approve them (`/memory trust`).
- Saving a memory asks you first when she has read a web page or used an MCP tool in the conversation, and whenever it is for every project.

**Does memory help on your project?** `syl memory-eval tasks.toml` runs your own tasks several times with memory and without, in a scratch clone, and compares how many pass and what they cost. It calls the model for every run, so it says how many first and asks.
```toml
runs = 3

[[task]]
name   = "fix-flaky-test"
prompt = "tests/pool.rs fails now and then. Find out why and fix it."
check  = "cargo test --test pool"   # run in the container; passes when it exits 0
commit = "HEAD~3"                   # where to start (default: HEAD)
```

## The Oaths

1. **Action over words** — She uses her tools immediately rather than describing what she *would* do.
2. **Verification** — After changes, she confirms they work.
3. **Honesty** — If something fails, she reports the exact error.
4. **Transparency** — Before modifying files, she shows the diff.

---

→ **[Architecture & Internals](docs/architecture.md)** — streaming, compaction, rate limiting, SSH forwarding, container lifecycle, model discovery, status bars

MIT License · *"Life before death. Strength before weakness. Journey before destination."*
