# Kara

**Kara runs on your machine. Intelligence runs wherever your compute is.**

Kara is a local-first coding agent with a native Rust core, a terminal
interface and a thin VS Code extension. Describe a task in plain language;
Kara searches the repository, reads the relevant code, edits it, runs the
tests, recovers from failures and reports what changed.

- One small native binary. No Node.js or Python runtime required.
- No account, no subscription, no Kara-hosted service, no telemetry.
- No message, token, daily or monthly quota. Kara does not meter usage.
- Inference runs where you choose: on this machine, on another machine you
  own, or on any OpenAI-compatible endpoint you control.

> **Status: 0.1.2, pre-release.** Kara works end to end with real models,
> but has not yet been used by people outside the project. See
> [docs/RELEASE_CHECKLIST.md](docs/RELEASE_CHECKLIST.md).

## Same Kara on every machine

Kara Core does not require a GPU, a minimum amount of RAM, or a local model.
It detects what the machine has (RAM, CPU architecture, accelerators, disk)
and adapts:

| Machine | What happens |
|---|---|
| 2 GB laptop | Kara runs fully as an agent, with an optional 0.8B local model (asked before any download). Good for questions, weak at code changes; `kara connect` or an endpoint such as Ollama, LM Studio or vLLM does better. |
| 4 GB laptop | The same, with a 2B model when about 1.7 GB is free, else the 0.8B one. With less free memory than the model file takes, answers drop below a word per second. |
| 8 GB laptop | The same 2B model, held in memory. Check its edits. |
| 16 GB laptop | The same, with a 4B model. |
| Workstation with a large GPU | Same Kara, with a large local model, and it can share that inference with your other machines (`kara serve --inference`). |

No model is downloaded because Kara or the extension was installed. Local
inference starts only after you choose it.

## What it looks like

```
$ kara
Kara 0.1.2 · Kara runs on your machine. Intelligence runs wherever your compute is.
Inference:   Qwen3-4B Q4_K_M (local, 32k context)
Repository:  shop (git: main) · python
Permissions: workspace · /help for commands, Ctrl-C cancels a running task, Ctrl-D exits

› The cart discount tests are failing. Find the bug and fix it.
→ read shop/cart.py  ✓ shop/cart.py (1-30 of 30 lines)
→ edit shop/cart.py  ✓ shop/cart.py (+1 -1)
  ~ shop/cart.py (+1 −1)
      -        return round(self.total() * percent / 100)
      +        return round(self.total() * (1 - percent / 100))
→ test: python3 -m unittest test.test_cart  ✓ PASSED: 4 passed, 0 failed (0.1s)
  tests passed: 4 passed, 0 failed
The bug was in `apply_discount`: it returned the discount instead of the
discounted total. All four tests in test/test_cart.py pass.

Changed:
  shop/cart.py
```

That run used a 4B model on a 16 GB laptop. If the model claims success
while tests fail, or claims an edit that never applied, Kara pushes back and
reports the real state instead of the claim.

## Install

```sh
# macOS / Linux
curl -fsSL https://raw.githubusercontent.com/iamzayn19/kara/main/scripts/install.sh | sh

# Windows (PowerShell)
irm https://raw.githubusercontent.com/iamzayn19/kara/main/scripts/install.ps1 | iex

# From source (Rust stable)
cargo install --git https://github.com/iamzayn19/kara kara-cli
```

Installers verify the release's `SHA256SUMS`. Homebrew and winget packages
are generated with each release ([packaging/](packaging/README.md)).

## Choose where inference runs

```sh
kara doctor                                   # what this machine can do
kara models                                   # local models that fit, if any

# Local (optional): download a model after reviewing size, memory and license
kara models pull qwen3.5-4b-q4_k_m

# Another machine you own
#   on the machine with the GPU:
kara serve --inference --listen 0.0.0.0:7878  # prints a token
#   on this machine:
kara connect http://gpu-box:7878 --token <token>

# An OpenAI-compatible server you run
kara config set inference.provider ollama     # or lmstudio, vllm, openai_compat
kara config set inference.model qwen3:8b
```

See [INFERENCE.md](INFERENCE.md).

## Talk to it

```
› Explain how payments work in this repository.
› Fix the failing authentication specs.
› Add pagination to the users endpoint and test it.
› Review my current diff.
› Find the race condition in the request counter.
```

In the terminal: Enter sends, ↑/↓ recall history, PageUp/PageDown scroll,
Ctrl-C stops a running task (or clears the line), Ctrl-D on an empty line
exits. Line editing follows the shell: Ctrl-A/Ctrl-E start/end, Ctrl-U/Ctrl-K
delete to start/end, Ctrl-W or Alt-Backspace delete a word.

### Slash commands

| | |
|---|---|
| `/morpheus <task>` (`/plan`) | Investigate, explain the approach, list files and tests involved, and wait for `/approve` before changing anything. |
| `/oracle` (`/review`) | Risk review of the current diff by severity, with `path:line`. |
| `/matrix` | What Kara sees: repository stats, active files and symbols, your changes vs. Kara's, inference, context usage, tools, task. |
| `/diff` `/undo` `/git` | Inspect and roll back Kara's changes. Your own edits are never overwritten. |
| `/test` `/lint` `/build` | Run the project's detected commands. |
| `/model` `/models` `/model auto` | Show and switch inference. |
| `/permissions [mode]` | Show or change the permission mode for this session. |
| `/status` `/context` `/compact` `/clear` `/doctor` `/privacy` `/sessions` `/help` `/exit` | |

Non-interactive: `kara run "fix the failing tests"`, `kara run --plan ...`,
`kara run --review`, `kara undo`.

## Permissions

| Mode | Behaviour |
|---|---|
| `ask` | Reading, searching and tests run freely; every edit and shell command asks. |
| `workspace` (default) | Edits, tests, lint and builds inside the workspace run freely; risky or out-of-workspace actions ask. |
| `full` | Broad tool execution (shell, deletes, network, commits) without asking. |

In every mode, secrets, `sudo`, `git push`, destructive commands and paths
outside the workspace ask each time. `full` can only be enabled by you
(`kara config set permissions.mode full`, `--permissions full`, `/permissions full`
or a user-level editor setting), never by a repository's `.kara/config.toml`
or a workspace's `.vscode/settings.json`. See [SECURITY.md](SECURITY.md).

## VS Code

[`extensions/vscode`](extensions/vscode) is a thin client of the same Kara
binary: chat with streaming, tool activity, permission prompts, diff preview
with accept/reject, selection and diagnostics context, `/matrix`,
`/morpheus`, `/oracle`, `/model`, `/models` and `/status`. It uses `kara` from
PATH or downloads the release binary into Kara's data directory (checksums
verified). It never downloads a model on its own, and the CLI and editor
share one set of models.

## Desktop app

[`apps/desktop`](apps/desktop) is a full editor window around the same Kara:
chat with Execute/Plan/Review modes, a file explorer (new, rename, move to
Trash/Recycle Bin), a Monaco editor with side-by-side diffs whose open
files follow Kara's edits, an integrated terminal (Cmd/Ctrl+J), find in
files (Shift+Cmd/Ctrl+F), quick open (Cmd/Ctrl+P), a command palette
(Shift+Cmd/Ctrl+P) and the git branch in the status bar. Cmd/Ctrl+/ lists
every shortcut. Each installer ships its own `kara` binary, so nothing
else needs to be installed first.

On a machine too small for a local model, Settings → *Where inference runs*
points the app at another Kara machine you own or at a model server
(Ollama, LM Studio, vLLM, or any OpenAI-compatible endpoint).

Installers (`.dmg` for Apple Silicon and Intel Macs, `.exe`/`.msi` for
Windows, `.deb`/`.AppImage` for Linux) come from the
[Desktop installers](.github/workflows/desktop-installers.yml) workflow. They
are not signed with a developer certificate yet:

- macOS: open the `.dmg`, drag Kara to Applications, then right-click Kara and
  choose Open the first time (or allow it under System Settings → Privacy &
  Security).
- Windows: SmartScreen shows "Windows protected your PC"; choose More info →
  Run anyway.

From source: `cd apps/desktop && npm ci && npm run tauri dev`.

## Files and configuration

| | Configuration | Data (models, cache, logs, sessions, managed binary) |
|---|---|---|
| macOS | `~/Library/Application Support/Kara/` | `~/Library/Application Support/Kara/` |
| Linux | `~/.config/kara/` | `~/.local/share/kara/` |
| Windows | `%APPDATA%\Kara\` | `%LOCALAPPDATA%\Kara\` |

```sh
kara config get permissions.mode
kara config set permissions.mode ask
kara config path
```

See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

## Languages

Kara works on any text repository. Language packs add symbol extraction and
test/lint/build discovery for Ruby, Python, JavaScript, TypeScript, Rust, Go,
Java, C, C++, C#, PHP, Swift, Kotlin, Shell, HTML/CSS and SQL
([LANGUAGE_SUPPORT.md](LANGUAGE_SUPPORT.md)).

## Notes

- Kara itself has no usage limits. Hardware, electricity and the licenses of
  the models you choose are yours to consider.
- Downloads come from third parties (GitHub, Hugging Face). Kara pins and
  verifies them, but cannot guarantee those services.
- Experimental in 0.1: Tree-sitter symbol extraction and LSP integration are
  planned; v0.1 uses pattern-based symbols and runs type checkers for
  diagnostics.

## Documentation

[ARCHITECTURE.md](ARCHITECTURE.md) · [INFERENCE.md](INFERENCE.md) ·
[SECURITY.md](SECURITY.md) · [PRIVACY.md](PRIVACY.md) ·
[LANGUAGE_SUPPORT.md](LANGUAGE_SUPPORT.md) · [DEVELOPMENT.md](DEVELOPMENT.md) ·
[CONTRIBUTING.md](CONTRIBUTING.md) · [CHANGELOG.md](CHANGELOG.md) ·
[Configuration](docs/CONFIGURATION.md) · [Protocol](docs/PROTOCOL.md) ·
[Manual test plan](docs/MANUAL_TEST_PLAN.md)

## License

Apache-2.0. Copyright 2026 Muhammad Zain Ul Abidin (iamzayn19).
