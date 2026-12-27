# AI Desktop Pet

A local AI desktop pet built with Tauri, Vue, Rust, and Canvas. It provides a small companion window, chat UI, direct API agent mode, local memory, weather reminders, text-to-speech, scheduled tasks, and optional desktop automation tools.

## Features

- Desktop pet with multiple character/rendering modes
- Chat dashboard with streaming AI responses and tool traces
- Four local CLI backends with independent conversation windows, per-session history, model selection and resume IDs for Claude Code, Codex, DeepSeek Harness and OpenCode
- Sequential role handoffs and dependency-aware task scheduling with explicit worker assignments
- Per-session permission controls for Claude Code, Codex and DeepSeek Harness. OpenCode follows its local non-interactive policy.
- Direct API profiles for OpenAI-compatible chat/completions APIs
- Local SQLite storage for conversation history, memories, clipboard items, and scheduled tasks
- Weather bar and daily weather greeting with a fallback weather provider
- Text-to-speech support through Edge TTS
- Optional computer-use tools for screenshots, mouse/keyboard, windows, and browsers
- Custom pixel pet workshop for user-generated pet sprites

## Tech Stack

- Tauri v2
- Rust
- Vue 3
- Pinia
- Vite
- SQLite

## Requirements

- Windows 10/11
- Node.js 22 or newer
- Rust 1.77 or newer
- Optional backends include Claude Code, Codex, DeepSeek Harness (`dsh`), OpenCode v1 (`opencode`) and OpenAI-compatible API profiles. Install the ones you use.

## Development

```bash
npm install
npm run tauri dev
```

## Build

```bash
npm run tauri build
```

The NSIS installer is generated under:

```text
src-tauri/target/release/bundle/nsis/
```

For the local desktop shortcut workflow used by this project:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\create_shortcut.ps1
```

## Configuration

Runtime settings, chat history, memories, and API profiles are stored locally in the app data directory. API keys are stored through the system credential helper where supported and are not intended to be committed to the repository.

To use local Codex, install it with `npm install -g @openai/codex`, run `codex login`, then select **Codex** under **AI 后端与模型** in the dashboard or settings. The connection panel also provides login, refresh, and conversation reset controls. It uses your existing Codex authentication, model/provider configuration and `CODEX_HOME`, without copying credentials into the pet's settings.

Claude Code runs through the local `claude` CLI in `-p` (print) mode with `--output-format stream-json`, and keeps its own session for the pet. Because Claude's permission prompts have no terminal to land in when the pet drives it, the pet starts a small permission bridge: a loopback-only MCP HTTP server (`src-tauri/src/mcp_permission.rs`) exposing a single `confirm_permission` tool, handed to Claude with `--mcp-config`, `--permission-prompt-tool mcp__pet__confirm_permission` and `--permission-prompts host`. Anything the session's permission mode would prompt for now appears in the same confirmation window the Direct API backend uses — with the tool name, the command or path, and the full tool input — and the answer goes back as `{"behavior":"allow"}` or `{"behavior":"deny","message":…}`; a denial is reported to the model, and a 120-second timeout denies. On Windows the shell tool is `PowerShell` rather than `Bash`, which the bridge handles by reading what Claude sends instead of assuming names. The server listens only on 127.0.0.1, on a random port, under a random per-run path token, so another local process cannot drive the pet's dialogs. Permission is chosen per conversation from the permission chip in the chat composer (main chat, the Claude Code / Codex / DSH agent windows, the multi-pane session board, and the pet chat window), which writes `chat_sessions.permission` for that conversation only. The presets are 跟随本机配置 (the `--permission-mode` argument is omitted, and this is the reset option), `auto` (only risky calls prompt), `manual` (everything prompts), `acceptEdits`, `plan`, `dontAsk`, or `bypassPermissions` (no checks at all). The choice is applied to the next Claude process; it does not edit your Claude Code settings files.
Codex runs through [`codex exec --json`](https://developers.openai.com/codex/noninteractive), resumes only the thread created for the pet, and resets its context when you start a new conversation or change backend/personality/profession. Session continuity lasts while the app is running. Its working directory is `codex-workspace` under the app data directory (shown in the connection panel). The chat shows Codex's own trajectory while it runs: `reasoning` items stream into the collapsible 思考过程 block, and `command_execution`, `file_change`, `web_search`, `mcp_tool_call`, `todo_list` and Codex's repeated configuration notices become tool rows with their command, changed files, exit code, duration and output. Reasoning summaries are requested with `-c model_reasoning_summary="detailed"`, because this machine's default configuration emits no `reasoning` items at all — without it the thinking block would always be empty. Permission is chosen per conversation from the permission chip (`read-only`, `workspace-write` (default) or `danger-full-access`); approvals stay disabled in every case: `codex exec` is a one-way event stream with no channel to answer an approval request, so operations requiring extra permission fail instead of waiting for a hidden prompt — surfacing Codex prompts would mean moving this backend to `codex app-server`, whose JSON-RPC protocol carries `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/permissions/requestApproval` and `item/tool/requestUserInput`. The existing Direct API tool permission controls apply only to the Direct API backend.

To use local DeepSeek Harness, install it with `npm install -g @deepseek-ai/dsh`, configure a model once (run `dsh web` and add one on the **Models** page, or export `DEEPSEEK_API_KEY`), then select **DeepSeek Harness** under **AI 后端与模型**. The connection panel shows the CLI version, the model from your DSH settings, the pet profile and the working directory, and opens your DSH home folder for configuration. Its permission chip in each conversation maps the preset to `DSH_PERMISSION_MODE` at turn start: 跟随本机配置 (leave the variable alone), `read-only`, `workspace-write`, `workspace-write-auto` (keep the workspace sandbox but auto-approve escalation requests without a dialog), or `danger-full-access` (sandbox and approval prompts off). The choice is applied to the next `dsh` process; it does not rewrite your DSH settings or profile overlays.

The pet boots DSH through its own profile, `$DSH_HOME/profiles/dsh-pet`, which mounts the shipped `dsh-base` and `dsh-headless` bundles and then replaces the shipped one-shot app with the pet's own runner plugin (`plugins/pet-runner.mjs`, generated from `src-tauri/dsh/pet-runner.mjs`). Your own `headless` profile overlays are never loaded into a pet turn, while login, model/provider choice, permission presets and the machine-level `$DSH_HOME/cordis.patch.yml` all keep coming from your DSH home; no credential is copied into the pet. The pet maintains only its own patch layer: your edits to that file are preserved and the pet's rows are appended after them.

The runner drives the same core API the shipped app uses (`agentDefaultModel` / `agents` / `sessions`) but subscribes to `session/event` and speaks a small JSONL protocol on stdout, so the pet gets what Codex and Claude Code give it: reasoning deltas, streamed answer text, tool-call/tool-result events in the tool trace panel, and a real resumable session (`--resume`, flushed before exit). The task text travels in a prompt file instead of an argument, so long prompts are no longer bounded by the Windows command line; very large first-turn replays are still trimmed from the middle (oldest transcript entries first) with the omission marked in the task text. Its working directory is `dsh-workspace` under the app data directory and is the root of DSH's own sandbox.

DSH asks the pet for permission through its own approval seam (`ctx.approval.request`), and the pet's runner plugin answers it: sandboxed commands run without prompting, but when the agent wants to step outside the sandbox it must request escalation (`sandbox_permissions` + a one-sentence `justification`), and that request is forwarded to the pet's confirmation window — the same `ai-tool-confirm` panel the Direct API backend uses, showing the command, the arguments and the escalation reason, with 允许/拒绝. The answer goes back over the child's stdin as `allowed-once` or `rejected`; a rejection is final for that command, a 120-second timeout denies (fail closed), and DSH records both the ask and the outcome in the session log. Because the seam has no remember-forever grant, "allow" applies to that one call. This only works while the session's approval policy is `ask` (the default `workspace-write` preset); under the `danger-full-access` preset the policy is `never`, prompts are disabled and anything needing approval is rejected outright. The pet's `workspace-write-auto` option keeps the workspace-write sandbox but answers every escalation request with `allowed-once` itself, so the model can cross the boundary without a dialog.

Run `npm run verify:dsh-backend` to check the whole DSH path offline: it boots the real `dsh` CLI with a DSH home inside the repository, points the default model at `scripts/dsh-mock-provider.cjs` (an OpenAI-compatible mock that streams reasoning, a tool call and the final answer), and asserts reasoning deltas, the streamed answer, `--resume` continuity and the tool-event channel. Two further `#[ignore]`d tests (`cargo test --lib dsh::tests::local_cli_ -- --ignored`) run the same path against your own DSH login.

Weather defaults to a wttr.in-compatible endpoint and falls back to a secondary provider for supported Chinese city names when wttr.in is unavailable.

### OpenCode

The adapter targets [OpenCode v1.19.5](https://github.com/anomalyco/opencode/blob/v1.19.5/packages/opencode/src/cli/cmd/run.ts). If you need the tested version, install it with `npm install -g opencode-ai@1.19.5`. Use `opencode auth login` if your provider requires login and check `opencode models`. Open **系统设置 → AI 后端与模型 → OpenCode** to check the version and workspace, or use its own conversation window without changing your main backend. A successful version check confirms CLI discovery only.

The pet sends UTF-8 input to `opencode run --format json --thinking --pure`. Sessions resume by explicit ID. The adapter disables external plugins and never passes `--auto`. Local rules can allow actions, and interactive approval requests are denied in this mode. The pet can supply a memory summary. Its memory tools and approval dialog are unavailable to OpenCode. Check the local rules before using tools on a real project.

### Working with several agents

In **智能体工坊**, create a role with a local CLI or a Direct API profile. Mention built-ins as `@claude`, `@codex`, `@dsh` or `@opencode` with whitespace after each name. `@cc` also selects Claude Code when no custom role already has that name or ID. Legacy roles sharing a built-in name remain addressable by their own ID.

- **自由协同** queues the named roles in order. Each reads the shared chat, including previous replies and excluding private reasoning. Older messages may be omitted to fit the context budget. When handoffs are enabled, a role can delegate on a standalone line such as `@opencode 复核边界条件`. Quotes and fenced examples do not trigger handoffs. The queue allows up to 12 invocations in total and four per role. Stop cancels the active turn and pending work.
- **智能调度** plans work for two to four explicitly named roles. Every named worker must receive an assignment. Dependencies carry verified snapshots of upstream results. Updates invalidate dependent results and leave unrelated work intact. Configure a read-only assessment channel through Claude Code or Direct API. CLI work can produce isolated drafts, and applying changes to the main workspace is off by default.

For a practical example and test matrix, see the [four-CLI collaboration guide in Chinese](docs/orchestration/four-cli-collaboration.md).

**对话互动** provides the main chat and four dedicated windows. Each window has its own session list. You can change the bound agent, select a model, reopen an older thread, rename it or delete it. OpenCode model overrides use the full `provider/model` ID. Leaving the override empty follows the backend defaults. SQLite stores history and resume IDs per session. Role mentions and handoffs are handled in the main chat. Each dedicated window runs one agent per turn.

Run `npm run verify:multi-agent` and `npm run verify:chat-sessions` for routing and session tests, or `cargo test --manifest-path src-tauri/Cargo.toml --lib` for backend tests. With all four CLIs and the Rust dependencies installed, `npm run verify:cli-team` runs the real clients against local mock providers. It needs access to loopback sockets.

## Frontend regression checks

Run the complete offline frontend suite and production build from the repository root:

```bash
npm ci
npm run verify:frontend
npm run build
```

The combined verification command runs all configured Node unit suites and the custom pixel background checks. It does not launch Tauri, local CLI agents, or a browser, and it does not require API credentials. Use the individual browser and backend verification commands for those integration paths.

The seven desktop window views are loaded separately at startup. To verify that the always-on pet is not coupled to the dashboard and chat bundles, run:

```bash
npm run build -- --manifest
npm run verify:window-bundles
```

This reports estimated startup JavaScript and CSS bytes from the production import graph, not measured WebView latency.


## Repository Hygiene

Generated outputs such as `node_modules/`, `dist/`, `desktop-release/`, `src-tauri/target/`, bundled runtime resources, logs, temporary review files, and local lab artifacts are ignored.

Before publishing forks or releases, review local settings and generated assets to avoid accidentally sharing private data.

## License

MIT
