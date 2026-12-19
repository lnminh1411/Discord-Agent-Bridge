# Discord Agent Bridge

A Windows service in Rust that relays the Claude Code CLI and the Antigravity CLI (`agy`) to Discord. Each agent has one channel, and each channel keeps one conversation whose id never changes. Only the bot owner (`DISCORD_OWNER_ID`) gets answers.

It shares the ESP32 PC Control board's bot token and reads the Discord keys from the board's `settings.h`. The board keeps its guild-scoped `/actions`; the bridge registers global commands and uses `ab:` custom ids, so neither answers the other's controls.

## What you see in Discord

| Event | Shown as |
|---|---|
| Your message | 👀 reaction when the bridge receives it, ⏳ when it is queued behind a running turn |
| Thinking, tool calls, plan/todo updates | Small grey "process" messages (`-#` text, ⏳/✅/❌ per tool). Each is deleted 10 minutes after its turn ends (`thinking_ttl_s`). The deadline is stored in SQLite, so a service or PC restart only delays it |
| The answer | Normal messages, split at 1900 characters without breaking code fences, ending with a small footer: model, context size, output tokens, time, cost (Claude) |
| Permission prompt | Embed with a ping: Allow / Always allow / Deny (+ Deny with note for Claude) |
| Question from the agent (Claude AskUserQuestion, agy ask_question) | Embed with one dropdown per question, "Other…" opens a text box, ✍ Type answers for free text |
| Claude plan approval (ExitPlanMode) | Embed: Approve / Approve + accept edits / Keep planning… |
| Compaction | Embed "Conversation compacted" with trigger and tokens before |
| CLI not logged in | Embed with a ping and the fix (`claude auth login` / `agy login`), deleted after 5 minutes |
| Rate limit, process restart, lost agy conversation | Embed, deleted after 5 minutes |
| Turn error | Red embed |

Embeds still waiting for a click when the bridge restarts are marked "Expired". Messages you send while the bridge is down are picked up when it starts (it looks for owner messages after the last one it handled that have no 👀 from it).

When the PC is off or the bridge is down, the ESP32 board answers instead: it posts "PC is off" or "Agent bridge unreachable" (no 👀 within 20 s), deleted after 5 minutes. On start the bridge also deletes any of those the board could not (any bot message whose footer or last line reads `auto-delete <N>s` once N seconds have passed).

## Commands

Slash commands are global and act on the agent of the channel you use them in. The ones that answer at once also work typed as text (`/model`, `/mode opus`, ...).

| Command | Effect |
|---|---|
| `/stop` | Interrupt the current turn; queued messages are dropped |
| `/compact [instructions]` | Compact now (same conversation id) |
| `/model [name]` | Show or switch the model (autocomplete). Claude: kept for later restarts |
| `/mode [mode]` | Claude: `default`, `acceptEdits`, `auto`, `plan`, `bypassPermissions`. agy: `default`, `accept-edits`, `auto`, `plan` |
| `/effort [level]` | Claude: `--effort` (the CLI restarts, same conversation). agy: thinking level |
| `/permissions ask\|skip` | Bridge-level auto-approve of every permission prompt, both agents. Questions and plan approvals still ask |
| `/cmd name [args]` | Any slash command or skill of the agent (autocomplete from the agent's own list) |
| `/status` | Conversation id, model, mode, effort, context, PID, restarts, queue |
| `/restart` | Restart the CLI process; the conversation resumes |

Any other `/name ...` typed as text goes to the agent as is. `/clear`, `/new`, `/reset`, `/resume`, `/fork`, `/login`, `/logout`, `/exit`, `/quit` are blocked so the conversation id stays the same.

Attachments: images go to the agent as images (under 8 MB); other files are saved to `state\uploads\` and their path is added to the prompt.

## How it runs

- Claude: one long-lived `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --permission-prompt-tool stdio --allow-dangerously-skip-permissions --add-dir C:\ --add-dir E:\ --add-dir J:\` in `K:\`. First start `--session-id <uuid>`, every later start `--resume <uuid>`.
- agy: `agy acp` (Agent Client Protocol, JSON-RPC on stdio) in `K:\`. `session/new` once, then `session/resume` (falls back to `session/load`; a new conversation only if both fail, announced in an embed).
- A crashed CLI restarts after 3 s, doubling to 2 min. Every child is in a kill-on-close job object, so stopping the service ends the CLIs and their shells.
- The service runs as your Windows account so the CLIs find their sign-ins. The process runs in session 0, so desktop tools (screenshots, GUI automation) do not work from it.

## Setup

1. The bot needs the Message Content intent (Developer Portal, Bot, Privileged Gateway Intents). It is already on for the board's bot.
2. Channels: set `DISCORD_CH_CLAUDE` / `DISCORD_CH_AGY` in the board's `settings.h`, or let the bridge create `#claude` and `#antigravity` in `DISCORD_GUILD_ID` (it stores their ids in `state\bridge.db`).
3. Elevated PowerShell: `.\Install-Service.ps1` (asks for your Windows password once). `-Uninstall` removes it.
4. Console run for testing: `cargo run -- run` (stop the service first; a second copy refuses to start).

`agent-bridge check` prints the resolved configuration.

## Configuration

Optional `config.toml` beside the repo root (git-ignored). Every key falls back to a default:

| Key | Default |
|---|---|
| `settings_h` | `E:\ESP32 PC Controller\firmware\main\settings.h` (Discord keys come from it) |
| `token`, `owner_id`, `guild_id`, `ch_claude`, `ch_agy` | from `settings.h`: `DISCORD_TOKEN`, `DISCORD_OWNER_ID`, `DISCORD_GUILD_ID`, `DISCORD_CH_CLAUDE`, `DISCORD_CH_AGY` |
| `claude_exe` | `%USERPROFILE%\.local\bin\claude.exe` |
| `agy_exe` | `%USERPROFILE%\AppData\Local\agy\bin\agy.exe` |
| `workdir` | `K:\` |
| `add_dirs` | `["C:\\", "E:\\", "J:\\"]` |
| `state_dir` | `E:\Discord Agent Bridge\state` (SQLite, logs, uploads) |
| `thinking_ttl_s` | 600 |
| `notice_ttl_s` | 300 |
| `create_channels` | true |
| `agy_model` | `gemini-helium` (set when the agy conversation opens; a `/model` choice replaces it and is kept) |

Logs: `state\logs\bridge.<date>.log` (14 days). `BRIDGE_LOG` sets the filter, for example `agent_bridge=debug`.

## Layout

| Path | What |
|---|---|
| `src/main.rs` | Entry: `run` (console), `service`, `check` |
| `src/service.rs` | Windows service `AgentBridge` |
| `src/config.rs` | `config.toml` + `settings.h` |
| `src/store.rs` | SQLite: conversation ids, settings, deletion deadlines, waiting embeds |
| `src/sys.rs` | Job object, user environment from HKCU, single-instance mutex |
| `src/agent/claude.rs` | Claude stream-json + control protocol driver |
| `src/agent/agy.rs` | agy ACP driver |
| `src/bot/mod.rs` | Gateway handler, channel setup, attachments, catch-up |
| `src/bot/slot.rs` | Per-channel renderer: process pages, answer messages, embeds |
| `src/bot/commands.rs` | Slash and text commands |
| `src/bot/reaper.rs` | Deletes due messages, sweeps `auto-delete <N>s` markers |
| `Install-Service.ps1` | Build, install, update, uninstall |

## License

MIT, see [LICENSE](LICENSE).
