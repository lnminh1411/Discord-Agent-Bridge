//! Global slash commands. Each acts on the agent of the channel it is used in.
//! The board keeps its guild-scoped /actions; global commands never touch it.

use super::Shared;
use super::blocked_command;
use super::slot::SlotMsg;
use super::text::trunc;
use crate::agent::{AgentCmd, Kind};
use serenity::all::*;
use std::sync::atomic::Ordering;

fn opt(kind: CommandOptionType, name: &str, desc: &str, required: bool, auto: bool) -> CreateCommandOption {
    CreateCommandOption::new(kind, name, desc).required(required).set_autocomplete(auto)
}

pub fn definitions() -> Vec<CreateCommand> {
    use CommandOptionType::String as S;
    vec![
        CreateCommand::new("stop").description("Interrupt the agent's current turn (queued messages are dropped)"),
        CreateCommand::new("compact").description("Compact the conversation now (same conversation id)").add_option(opt(S, "instructions", "What the summary should keep", false, false)),
        CreateCommand::new("model").description("Show or switch the model").add_option(opt(S, "name", "Model", false, true)),
        CreateCommand::new("mode").description("Show or switch the permission / plan mode").add_option(opt(S, "mode", "Mode", false, true)),
        CreateCommand::new("effort").description("Show or switch reasoning effort / thinking level").add_option(opt(S, "level", "Level", false, true)),
        CreateCommand::new("permissions")
            .description("Ask before tools (embed with buttons) or skip every prompt")
            .add_option(CreateCommandOption::new(S, "action", "ask or skip").required(true).add_string_choice("ask: embed with buttons", "ask").add_string_choice("skip: approve everything", "skip")),
        CreateCommand::new("cmd")
            .description("Run one of the agent's own slash commands or skills")
            .add_option(opt(S, "name", "Command", true, true))
            .add_option(opt(S, "args", "Arguments", false, false)),
        CreateCommand::new("status").description("Conversation id, model, mode, context, process state"),
        CreateCommand::new("restart").description("Restart the CLI process; the conversation id stays the same"),
    ]
}

fn str_opt(c: &CommandInteraction, name: &str) -> Option<String> {
    c.data.options().into_iter().find(|o| o.name == name).and_then(|o| match o.value {
        ResolvedValue::String(s) => Some(s.to_string()),
        _ => None,
    })
}

async fn reply(ctx: &Context, c: &CommandInteraction, text: String) {
    let m = CreateInteractionResponseMessage::new().content(trunc(&text, 1990)).ephemeral(true);
    if let Err(e) = c.create_response(&ctx.http, CreateInteractionResponse::Message(m)).await {
        tracing::warn!("command reply: {e}");
    }
}

pub async fn handle(shared: &Shared, ctx: &Context, c: CommandInteraction) {
    let name = c.data.name.as_str();
    if !definitions().iter().any(|_| true) || !["stop", "compact", "model", "mode", "effort", "permissions", "cmd", "status", "restart"].contains(&name) {
        return; // the board's /actions
    }
    if c.user.id.get() != shared.cfg.owner {
        return;
    }
    let Some(slot) = shared.slot(c.channel_id) else {
        let chans: Vec<String> = [Kind::Claude, Kind::Agy].iter().filter_map(|k| shared.channel_of(*k)).map(|ch| format!("<#{ch}>")).collect();
        reply(ctx, &c, format!("Use this in {}.", chans.join(" or "))).await;
        return;
    };
    match name {
        "compact" => {
            let text = match str_opt(&c, "instructions") {
                Some(i) => format!("/compact {i}"),
                None => "/compact".into(),
            };
            prompt(&slot, &c, ctx, text).await;
        }
        "cmd" => {
            let n = str_opt(&c, "name").unwrap_or_default();
            let n = n.trim_start_matches('/');
            let text = match str_opt(&c, "args") {
                Some(a) => format!("/{n} {a}"),
                None => format!("/{n}"),
            };
            prompt(&slot, &c, ctx, text).await;
        }
        _ => {
            let arg = ["name", "mode", "level", "action"].iter().find_map(|k| str_opt(&c, k));
            if let Some(text) = exec(shared, &slot, name, arg) {
                reply(ctx, &c, text).await;
            }
        }
    }
}

/// Bridge commands that answer at once (slash or typed as text). None: not one of them.
pub fn exec(shared: &Shared, slot: &super::slot::SlotRef, name: &str, arg: Option<String>) -> Option<String> {
    let send = |cmd: AgentCmd| {
        let _ = slot.tx.send(SlotMsg::Cmd(cmd));
    };
    let info = slot.info.read().unwrap().clone();
    let agent = slot.kind.name();
    let arg = arg.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    Some(match name {
        "stop" => {
            send(AgentCmd::Interrupt);
            format!("⏹ Interrupt sent to {agent}.")
        }
        "model" => match arg {
            Some(m) => {
                send(AgentCmd::SetModel(m.clone()));
                format!("Model → `{m}`")
            }
            None => {
                let list = info.models.iter().map(|(v, n)| format!("`{v}` {n}")).collect::<Vec<_>>().join("\n");
                format!("Current: `{}`\n{list}", info.model.unwrap_or_else(|| "?".into()))
            }
        },
        "mode" => match arg {
            Some(m) => {
                send(AgentCmd::SetMode(m.clone()));
                format!("Mode → `{m}`")
            }
            None => {
                let list = info.modes.iter().map(|(v, n)| format!("`{v}` {n}")).collect::<Vec<_>>().join("\n");
                format!("Current: `{}`\n{list}", info.mode.unwrap_or_else(|| "?".into()))
            }
        },
        "effort" => match arg {
            Some(l) => {
                send(AgentCmd::SetEffort(l.clone()));
                let note = if slot.kind == Kind::Claude { " (Claude restarts to apply it; same conversation)" } else { "" };
                format!("Effort → `{l}`{note}")
            }
            None => format!("Current: `{}`\nLevels: {}", info.effort.unwrap_or_else(|| "default".into()), info.efforts.join(", ")),
        },
        "permissions" => match arg.as_deref() {
            Some("skip") | Some("ask") => {
                let skip = arg.as_deref() == Some("skip");
                slot.auto_approve.store(skip, Ordering::Relaxed);
                shared.store.set(&format!("{}.auto_approve", slot.kind.key()), if skip { "1" } else { "0" });
                if skip {
                    format!("🔓 {agent}: every permission prompt is approved automatically (questions and plan approvals still ask). `/permissions ask` to undo.")
                } else {
                    format!("🔐 {agent}: permission prompts come as embeds with buttons.")
                }
            }
            _ => format!("Permissions: {}. Use `/permissions ask` or `/permissions skip`.", if slot.auto_approve.load(Ordering::Relaxed) { "skip" } else { "ask" }),
        },
        "status" => format!(
            "**{agent}** · {}\nConversation: `{}`{}\nModel: `{}` · Mode: `{}` · Effort: `{}`\nContext: {}\nPermissions: {}\nPID {} · restarts {} · queued {}",
            info.state,
            info.session_id.unwrap_or_else(|| "?".into()),
            info.title.map(|t| format!(" ({t})")).unwrap_or_default(),
            info.model.unwrap_or_else(|| "?".into()),
            info.mode.unwrap_or_else(|| "?".into()),
            info.effort.unwrap_or_else(|| "default".into()),
            info.context.unwrap_or_else(|| "?".into()),
            if slot.auto_approve.load(Ordering::Relaxed) { "skip (auto-approve)" } else { "ask" },
            info.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
            info.restarts,
            info.queued,
        ),
        "restart" => {
            send(AgentCmd::Restart);
            format!("↻ Restarting {agent}; conversation `{}` resumes.", info.session_id.unwrap_or_else(|| "?".into()))
        }
        _ => return None,
    })
}

async fn prompt(slot: &super::slot::SlotRef, c: &CommandInteraction, ctx: &Context, text: String) {
    if let Some(b) = blocked_command(&text) {
        reply(ctx, c, format!("`/{b}` is blocked: this channel keeps one conversation.")).await;
        return;
    }
    // a visible message so the reply has something to follow
    let m = CreateInteractionResponseMessage::new().content(format!("`{}`", trunc(&text, 1900)));
    if let Err(e) = c.create_response(&ctx.http, CreateInteractionResponse::Message(m)).await {
        tracing::warn!("command reply: {e}");
        return;
    }
    let msg_id = match c.get_response(&ctx.http).await {
        Ok(m) => m.id,
        Err(_) => return,
    };
    let _ = slot.tx.send(SlotMsg::Prompt { text, images: vec![], msg: msg_id });
}

pub async fn autocomplete(shared: &Shared, ctx: &Context, a: CommandInteraction) {
    if a.user.id.get() != shared.cfg.owner {
        return;
    }
    let Some(slot) = shared.slot(a.channel_id) else { return };
    let Some(focus) = a.data.autocomplete() else { return };
    let typed = focus.value.to_lowercase();
    let info = slot.info.read().unwrap().clone();
    let items: Vec<(String, String)> = match (a.data.name.as_str(), focus.name) {
        ("model", _) => info.models.clone(),
        ("mode", _) => info.modes.clone(),
        ("effort", _) => info.efforts.iter().map(|e| (e.clone(), String::new())).collect(),
        ("cmd", "name") => info.commands.iter().filter(|(n, _)| !super::BLOCKED.contains(&n.as_str())).cloned().collect(),
        _ => vec![],
    };
    let mut r = CreateAutocompleteResponse::new();
    for (v, d) in items.iter().filter(|(v, d)| typed.is_empty() || v.to_lowercase().contains(&typed) || d.to_lowercase().contains(&typed)).take(25) {
        let label = if d.is_empty() { v.clone() } else { format!("{v} · {d}") };
        r = r.add_string_choice(trunc(&label, 100), trunc(v, 100));
    }
    let _ = a.create_response(&ctx.http, CreateInteractionResponse::Autocomplete(r)).await;
}
