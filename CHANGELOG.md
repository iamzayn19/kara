# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.2] - 2026-12-29

### Changed

- Laptops with 2 and 4 GB of memory get a local model too (Qwen3.5-0.8B and
  2B). When little memory is free, Kara reads the model from disk as it runs
  instead of refusing to start, and says so when that will be very slow.
- Local models answer faster in longer tasks: each step no longer makes the
  model read the whole conversation again.

### Fixed

- The local model server no longer takes more memory with every step.
- A broken tool call from the model, or a conversation that outgrows its
  context, is retried instead of ending the task.

## [0.1.1] - 2026-12-29

### Added

- Kara desktop app (Tauri) for macOS, Windows and Linux, a third client of
  `kara serve --stdio` alongside the terminal and VS Code: project picker and
  recent projects, sessions, model picker with download progress,
  Execute/Plan/Review modes with an Approve plan button, per-file diffs with
  reject, undo, context-usage pill with compaction, diagnostics and privacy
  report in Settings, and recovery when the Kara process exits.
- Desktop editor pane: gitignore-aware file explorer with changed-file
  badges, Monaco editor with syntax highlighting, side-by-side diffs, and
  editable files saved with Cmd/Ctrl+S. A save is refused if the file
  changed on disk since it was opened, so it cannot overwrite Kara's edits.
- Desktop integrated terminal (Cmd/Ctrl+J) on a real PTY, find in files
  (Shift+Cmd/Ctrl+F), quick open (Cmd/Ctrl+P) and a command palette
  (Shift+Cmd/Ctrl+P).
- Desktop installers: `.dmg` (Apple Silicon and Intel), `.exe`/`.msi` and
  `.deb`/`.AppImage`, each bundling its own `kara` CLI, built and
  install-tested by the `Desktop installers` workflow. Unsigned for now.
- Desktop file tree: new file, new folder, rename and Move to Trash /
  Recycle Bin (recoverable), copy path and reveal in Finder / File
  Explorer; open a project by dropping its folder on the window.
- Desktop editor: open tabs follow changes on disk (reloaded when clean,
  warned when edited), diff tabs refresh after each turn, save all
  (Cmd/Ctrl+Alt+S), Ctrl+Tab between tabs, reopen closed tab
  (Cmd/Ctrl+Shift+T), cursor position and git branch in the status bar.
- Desktop Settings: choose where inference runs (this machine, another
  Kara machine, or Ollama / LM Studio / vLLM / an OpenAI-compatible
  server), app and engine versions, and the logs folder.
- Desktop: Cancel download button for model downloads (the partial file
  is kept and the next attempt resumes); a system notification when a
  turn finishes while the window is in the background; export the chat
  as Markdown; a keyboard shortcuts panel (Cmd/Ctrl+/); Up/Down in the
  chat box recall earlier prompts; ":42" in quick open goes to a line.
- Full-screen terminal UI for `kara` (ratatui).
- Editor protocol: `session/list`, `session/resume`, `fs/list`, `fs/read`,
  `fs/search`, `fs/write`, `fs/files` and `models/cancel` (see
  docs/PROTOCOL.md).
- "House of El" theme (red accent, blue for the user and live activity)
  across the desktop app, the terminal UI and the app icons; the VS Code
  extension now uses the Kara diamond mark.

### Changed

- Local inference checks current free memory before loading a model,
  refuses one that would need more than half the machine's RAM, and caps
  CPU threads by core count so weak machines stay responsive.
- The desktop app never falls back to the home directory as a project;
  it waits for a folder to be chosen.
- The full-screen terminal UI shares the line-mode prompt's input
  history file, so Up recalls prompts from earlier runs.
- Desktop permission and download prompts use the native dialog with
  labelled buttons instead of the webview's confirm box.

### Fixed

- Laptops with 8 GB of memory are offered a local model (Qwen3.5-2B) instead
  of none; 16 GB ones get Qwen3.5-4B, whose context needs a quarter of the
  memory.
- Windows: graphics built into the processor are no longer planned as a
  separate GPU, which left even 16 GB laptops without a model.
- If the graphics driver cannot run the model, Kara uses the processor.
- Only models that pass the memory check at load time are recommended, and
  that check no longer counts a model held by the graphics card.
- The model server no longer keeps up to 8 GB of old prompts in memory.
- Closing or restarting an editor mid-task no longer leaves the model
  server running and holding gigabytes of memory.
- macOS: free memory is measured correctly, so models that fit are no
  longer refused; when memory is tight Kara shortens the context, then
  tries a smaller installed model, and says when a model is too small for
  reliable code changes.
- An edit that leaves a Ruby, Python or JavaScript file unparseable is
  sent back to the model, and reported if it stays broken.
- An answer given without opening any file is sent back once; overview
  questions come with the start of the project's docs.
- Requests stay inside small context windows instead of failing with
  "exceeds the available context size".
- Desktop: every command in the / menu works, replies appear below the
  steps they follow, and the file tree leaves out `.git`.
- Stray `</think>` tags no longer show in answers.
- Desktop: restarting Kara or switching projects no longer reports a crash,
  and a real one fails waiting requests instead of leaving them hanging.
- When the configured local model isn't downloaded, Kara uses another
  installed model that fits instead of saying none is installed.
- Desktop: opening a project shows its files, and a missing model is one
  message with buttons instead of repeated terminal instructions.
- Desktop: file tree, editor, search and save no longer wait for a
  running turn to finish.
- Startup no longer hangs forever on a model server that accepts the
  connection but never answers (8 s limit on the model list).
- Desktop: asks before quitting (including Cmd+Q), switching projects or
  closing tabs with unsaved edits; files that aren't UTF-8 open
  read-only instead of being corrupted on save; opening a huge file
  reads only its first 2 MB.
- Desktop shortcuts work with non-Latin keyboard layouts (e.g. Urdu,
  Arabic); the terminal panel keeps multi-byte characters intact,
  follows the project and the theme, and opens PowerShell on Windows.
- Windows: `kara.exe` starts on machines without the Visual C++ runtime
  (0.1.0 needed `VCRUNTIME140.dll`).
- Windows: when the local model server can't start because the Visual C++
  runtime is missing, the error says so and how to install it.
- Chat export (desktop and VS Code) keeps blank lines inside code blocks,
  and the desktop app quotes every line of multi-line activity.
- Windows: no console windows behind the desktop app or VS Code; shell
  commands containing quotes now reach the program intact.
- Terminal UI: Ctrl/Alt key combinations no longer type letters; shell
  line-editing keys work.
- The workspace declares its real minimum Rust version (1.89).

### Security

- Bundled SQLite 3.54 (RUSTSEC-2026-0459), url 2.5.9 (RUSTSEC-2026-0592)
  and serde_json 1.0.157 (RUSTSEC-2026-0649/0650/0659); the unmaintained
  `chrono` is gone (RUSTSEC-2026-0543).
- rustls 0.23.46, rustls-webpki 0.103.16 and webpki-roots 1.0.11
  (RUSTSEC-2026-0346/0347/0348/0349/0381/0382); tokio 1.54.1
  (RUSTSEC-2026-0386); zip 9 (RUSTSEC-2026-0367/0368/0369; Kara's own
  extraction was not exposed, regression tests added); ratatui 0.30, which
  drops the unmaintained `paste` (RUSTSEC-2024-0436).

## [0.1.0] - 2026-10-06

First public version.

### Added

- `kara` interactive terminal agent: natural-language tasks, streamed output,
  tool activity, inline diff previews, test summaries, permission prompts,
  slash-command completion, history and multi-line input.
- Engineering loop with structured task state (plan, hypothesis,
  observations, files, tests, retries), a verification gate after edits,
  bounded failure recovery, stall detection and context compaction.
- Modes: plan (`/morpheus`, `/plan`) with approval, and risk review
  (`/oracle`, `/review`) of the current diff.
- `/matrix`: repository statistics, active files and symbols, change
  ownership, model, context usage, tools, task and agent state.
- 24 structured tools: file reading, listing and search, symbol definitions and
  references, edits (search/replace and tolerant unified-diff patches),
  insertion by line, create, move and delete, shell, targeted test/lint/build runs, diagnostics
  and read-only git.
- Undo journal: `/undo` and `kara undo` restore Kara's last change batch and
  never overwrite pre-existing or later user changes. Covers file tools and
  files changed by shell commands where the prior content is recoverable.
- Permission modes `ask`, `workspace` (default) and `full`, with hard
  boundaries for secrets, privilege escalation, git push, destructive
  commands and paths outside the workspace in every mode. `full` is only ever
  enabled by the user; repository configuration can only make Kara stricter.
- Configuration in platform directories with `kara config get/set`, and
  per-session `--permissions`, `--provider` and `--model`.
- Command risk classification, path confinement with symlink checks, secret
  redaction in tool output, and prompt-injection labelling.
- Repository index (SQLite, incremental) and task-to-file ranking. 16 language
  packs as data: Ruby, Python, JavaScript, TypeScript, Rust, Go, Java, C, C++,
  C#, PHP, Swift, Kotlin, Shell, HTML/CSS, SQL.
- One inference interface with three kinds of provider: an optional local
  runtime, another Kara machine you own (`kara serve --inference` /
  `kara connect`, bearer-token protected), and OpenAI-compatible endpoints
  (Ollama, LM Studio, vLLM, others). Kara Core does not depend on any
  specific runtime, model or accelerator.
- Hardware-adaptive local inference: detection of RAM, CPU architecture,
  accelerators and disk; models chosen by measured or provisional quality,
  tool calling, memory, context, license and download size; when nothing
  fits, Kara keeps working and recommends compute you own elsewhere. Nothing
  is downloaded without consent.
- Local runtime: pinned, SHA-256-verified llama.cpp builds per platform,
  loopback-only lifecycle, cleanup of runtimes orphaned by a killed Kara.
- `kara privacy`, computed from the effective configuration.
- `kara eval`: offline evaluation over fixture repositories (Python, Ruby,
  TypeScript, Rust, Go, Java) with an oracle mode for CI.
- `kara serve --stdio`: JSON-RPC 2.0 protocol for editors.
- VS Code extension: a thin client of the Kara binary with chat, streamed
  events, tool activity, diff preview with accept/reject, permission prompts,
  inference selection and connection, doctor, selection and diagnostics
  context. Security-sensitive settings are user-only. The managed binary and
  models are shared with the CLI.
- Release archives for macOS (arm64, x86_64), Linux (x86_64, arm64) and
  Windows (x86_64) with `SHA256SUMS`; install scripts; generated Homebrew
  formula and winget manifests.
- Optional, offline training tooling under `training/` (not required to run
  Kara).
