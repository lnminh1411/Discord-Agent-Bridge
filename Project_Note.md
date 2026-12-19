# Discord Agent Bridge: project note

Started 2026-12-19. Rust service relaying Claude Code + agy CLIs to Discord (#claude, #antigravity), owner only, one fixed conversation id per channel. User-facing doc: README.md. Architecture: `E:\System Architecture Documentation\Discord Agent Bridge\`.

## Decisions (user, 2026-12-19)
- Reuse the ESP32 board bot token (read from the board's settings.h). Board ignores non-`actions` slash commands and `ab:` custom ids; bridge uses global commands only (board's guild PUT cannot wipe them).
- Board posts "PC is off" / "Agent bridge unreachable" (no 👀 within 20 s) in the agent channels, footer `auto-delete 300s`. Bridge posts "not logged in" itself. Firmware part done by the ESP32 PC Control Board session.
- Permissions: embed + buttons; `/permissions skip` and `/mode bypassPermissions` skip them.
- Workdir `K:\`, add dirs `C:\ E:\ J:\`.

## Protocol facts found by probing (claude 2.1.323, agy 1.6.1)
- Claude: `--permission-prompt-tool stdio` turns permission prompts, AskUserQuestion and ExitPlanMode into `control_request can_use_tool`; answer with `control_response` (`behavior allow` + `updatedInput`, AskUserQuestion answers in `updatedInput.answers` keyed by question text). `initialize` control request returns the command list. `--resume` keeps the id (`--fork-session` would change it). Compaction: `system/compact_boundary` with `compact_metadata.pre_tokens`; `system/status` `compacting`.
- Claude `result.usage` sums every API call of the turn (2 calls = 2x the ~50k fixed context). Footer uses the last assistant message's usage instead.
- Sonnet in auto mode did not think on test prompts; thinking text arrives as `thinking_delta` when it does. Claude also emits `system/thinking_tokens` (payload logged at debug, not shown).
- agy ACP: `session/resume` works across processes; `agent_thought_chunk` = thinking; `request_permission` options are allow/deny (`allow_once`/`reject_once`); `ask_question` is a `tool_call` that ends the turn, the answer is the next prompt. Model/thinking level via `session/set_config_option` (`model`, `thought_level`), mode via `session/set_mode`.

## Compaction display
- agy sends no compaction event over ACP. The bridge infers it: a `/compact` turn posts the embed with context before (last `usage_update` before the turn) and after; outside `/compact`, a drop of 40% or more from over 40k between `usage_update`s counts as auto-compaction.
- Claude `compact_boundary` carries `pre_tokens` only. The embed shows "→ (shown after the next reply)" and is edited with the first assistant usage after compaction. The `/compact` turn's footer drops ctx (no API call, the old number would be stale).
- agy reports its stored model (gemini-4-neon) on every resume; the bridge re-applies `agy_model` / kv `agy.model` each time it opens the conversation.

## Self-test (debug builds only)
`BRIDGE_SELF_TEST=1 cargo run -- run`: the bot's own messages starting `🧪 ` count as the owner's; `🧪 ui p:<key>:<i>` / `🧪 ui q:<key>:<i>` fake clicks. Helper used: a script posting through the REST API with the token from settings.h. Trap: from Git Bash, a `/status` argument is rewritten to a Windows path; use `MSYS_NO_PATHCONV=1`.

## Verified live 2026-12-19 (console run)
Claude turn with tool + footer; agy turn with thinking + tools; agy permission embed + Allow (file written); Claude AskUserQuestion embed + answer; restart resumes both conversations (same ids, recall works); thinking page scheduled by one process deleted by the next; typed `/status`, `/model`; `/compact` embed.
Not yet clicked by a human: real buttons/selects/modals, Deny with note, ExitPlanMode embed, Claude thinking text, service mode.
