//! Discord side: gateway handler (owner-only), slash commands, attachments,
//! channel setup and the deletion reaper.

mod commands;
mod reaper;
pub mod slot;
mod text;

use crate::agent::{self, Image, Kind};
use crate::config::Config;
use crate::store::Store;
use base64::Engine;
use serenity::all::*;
use slot::{SlotMsg, SlotRef, UiEvent};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

pub struct Shared {
    pub cfg: Arc<Config>,
    pub store: Arc<Store>,
    pub env: Arc<HashMap<String, String>>,
    pub slots: RwLock<HashMap<u64, Arc<SlotRef>>>,
    pub bot_user: OnceLock<UserId>,
    started: AtomicBool,
}

impl Shared {
    pub fn slot(&self, ch: ChannelId) -> Option<Arc<SlotRef>> {
        self.slots.read().unwrap().get(&ch.get()).cloned()
    }
    pub fn channel_of(&self, kind: Kind) -> Option<ChannelId> {
        self.slots.read().unwrap().iter().find(|(_, s)| s.kind == kind).map(|(c, _)| ChannelId::new(*c))
    }
}

struct Handler {
    shared: Arc<Shared>,
}

/// Commands that would start, swap or leave the conversation: blocked so each
/// channel keeps its one conversation id.
pub const BLOCKED: [&str; 9] = ["clear", "new", "reset", "resume", "login", "logout", "exit", "quit", "fork"];

pub fn blocked_command(text: &str) -> Option<&'static str> {
    let t = text.trim_start();
    let name = t.strip_prefix('/')?.split_whitespace().next()?.to_lowercase();
    BLOCKED.iter().find(|b| **b == name).copied()
}

async fn find_or_create_channel(http: &Http, store: &Store, guild: GuildId, kind: Kind) -> Option<ChannelId> {
    let key = format!("channel.{}", kind.key());
    if let Some(id) = store.get(&key).and_then(|s| s.parse::<u64>().ok()) {
        if http.get_channel(ChannelId::new(id)).await.is_ok() {
            return Some(ChannelId::new(id));
        }
    }
    let name = match kind {
        Kind::Claude => "claude",
        Kind::Agy => "antigravity",
    };
    match guild.channels(http).await {
        Ok(chs) => {
            if let Some((id, _)) = chs.iter().find(|(_, c)| c.name == name && c.kind == ChannelType::Text) {
                store.set(&key, &id.get().to_string());
                return Some(*id);
            }
        }
        Err(e) => tracing::warn!("list channels: {e}"),
    }
    let topic = format!("{} on the PC, relayed by the Discord Agent Bridge. One conversation; type to talk, slash commands for control.", kind.name());
    match guild.create_channel(http, CreateChannel::new(name).kind(ChannelType::Text).topic(topic)).await {
        Ok(c) => {
            tracing::info!("created #{name} = {}", c.id);
            store.set(&key, &c.id.get().to_string());
            Some(c.id)
        }
        Err(e) => {
            tracing::warn!("create #{name}: {e}");
            None
        }
    }
}

impl Handler {
    async fn start_slots(&self, ctx: &Context) {
        if self.shared.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let cfg = &self.shared.cfg;
        let http = ctx.http.clone();
        let mut chans: Vec<(Kind, Option<ChannelId>)> = vec![(Kind::Claude, cfg.ch_claude.map(ChannelId::new)), (Kind::Agy, cfg.ch_agy.map(ChannelId::new))];
        for (kind, ch) in chans.iter_mut() {
            if ch.is_none() && cfg.create_channels {
                if let Some(g) = cfg.guild {
                    *ch = find_or_create_channel(&http, &self.shared.store, GuildId::new(g), *kind).await;
                }
            }
        }
        for (kind, ch) in chans {
            let Some(ch) = ch else {
                tracing::warn!("{}: no channel; agent not started", kind.key());
                continue;
            };
            let handle = match kind {
                Kind::Claude => agent::claude::spawn(cfg.clone(), self.shared.store.clone(), self.shared.env.clone()),
                Kind::Agy => agent::agy::spawn(cfg.clone(), self.shared.store.clone(), self.shared.env.clone()),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let auto = Arc::new(AtomicBool::new(self.shared.store.get(&format!("{}.auto_approve", kind.key())).as_deref() == Some("1")));
            let sref = Arc::new(SlotRef { kind, tx, info: handle.info.clone(), auto_approve: auto.clone() });
            self.shared.slots.write().unwrap().insert(ch.get(), sref);
            let s = slot::Slot::new(self.shared.clone(), http.clone(), kind, ch, handle.info.clone(), handle.cmd.clone(), auto);
            tokio::spawn(s.run(rx, handle.events));
            tracing::info!("{} relayed in channel {ch}", kind.name());
        }
        tokio::spawn(reaper::run(self.shared.clone(), http.clone()));
        // owner messages posted while the bridge was down
        let chans: Vec<u64> = self.shared.slots.read().unwrap().keys().copied().collect();
        for c in chans {
            let ch = ChannelId::new(c);
            let Some(last) = self.shared.store.get(&format!("last.{ch}")).and_then(|s| s.parse::<u64>().ok()) else { continue };
            let Ok(mut msgs) = ch.messages(&http, GetMessages::new().after(MessageId::new(last)).limit(50)).await else { continue };
            msgs.sort_by_key(|m| m.id);
            for m in msgs {
                if m.author.id.get() == self.shared.cfg.owner && !m.reactions.iter().any(|r| r.me) {
                    tracing::info!("catch-up: message {} in {ch}", m.id);
                    self.on_message(ctx.clone(), m).await;
                }
            }
        }
        if let Err(e) = Command::set_global_commands(&http, commands::definitions()).await {
            tracing::warn!("register commands: {e}");
        }
    }

    async fn on_message(&self, ctx: Context, msg: Message) {
        // debug builds only: the bot's own "🧪 " messages count as the owner's, for self-tests
        let self_test = cfg!(debug_assertions) && std::env::var_os("BRIDGE_SELF_TEST").is_some() && Some(msg.author.id) == self.shared.bot_user.get().copied() && msg.content.starts_with("🧪 ");
        if !self_test && (msg.author.bot || msg.author.id.get() != self.shared.cfg.owner) {
            return;
        }
        let mut msg = msg;
        if self_test {
            msg.content = msg.content.trim_start_matches("🧪 ").to_string();
            if let Some(rest) = msg.content.strip_prefix("ui ") {
                // "ui <kind>:<key>:<arg>" fakes a click
                if let (Some(slot), [kind, key, arg]) = (self.shared.slot(msg.channel_id), rest.split(':').collect::<Vec<_>>().as_slice()) {
                    let ev = match *kind {
                        "q" => UiEvent::Select { key: key.to_string(), qi: 0, values: vec![arg.to_string()], msg: msg.id },
                        _ => UiEvent::Button { key: key.to_string(), action: arg.to_string(), msg: msg.id },
                    };
                    let _ = slot.tx.send(SlotMsg::Ui(ev));
                }
                return;
            }
        }
        let Some(slot) = self.shared.slot(msg.channel_id) else { return };
        let _ = msg.react(&ctx.http, ReactionType::Unicode("👀".into())).await;
        self.shared.store.set(&format!("last.{}", msg.channel_id), &msg.id.get().to_string());
        // bridge commands typed as text: /model, /mode, /effort, /stop, /status, /permissions, /restart
        if let Some(rest) = msg.content.trim().strip_prefix('/') {
            let (name, arg) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, Some(b.to_string()))).unwrap_or((rest, None));
            if let Some(text) = commands::exec(&self.shared, &slot, &name.to_lowercase(), arg) {
                let _ = msg.reply(&ctx.http, text::trunc(&text, 1990)).await;
                return;
            }
        }
        if let Some(b) = blocked_command(&msg.content) {
            let _ = msg.reply(&ctx.http, format!("`/{b}` is blocked here: this channel keeps one conversation. Use `/compact` to shrink it.")).await;
            return;
        }
        let mut text = msg.content.clone();
        let mut images = vec![];
        for a in &msg.attachments {
            let mime = a.content_type.clone().unwrap_or_default();
            match a.download().await {
                Ok(bytes) if mime.starts_with("image/") && bytes.len() < 8_000_000 => {
                    images.push(Image { mime: mime.split(';').next().unwrap_or("image/png").to_string(), b64: base64::engine::general_purpose::STANDARD.encode(&bytes) });
                }
                Ok(bytes) => {
                    let dir = self.shared.cfg.state_dir.join("uploads");
                    let _ = std::fs::create_dir_all(&dir);
                    let safe: String = a.filename.chars().map(|c| if c.is_alphanumeric() || ".-_".contains(c) { c } else { '_' }).collect();
                    let path = dir.join(format!("{}_{}", msg.id, safe));
                    match std::fs::write(&path, &bytes) {
                        Ok(_) => text.push_str(&format!("\n\n[Attached file saved at {}]", path.display())),
                        Err(e) => tracing::warn!("save attachment: {e}"),
                    }
                }
                Err(e) => tracing::warn!("download attachment: {e}"),
            }
        }
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        if text.trim().is_empty() {
            text = "(image)".into();
        }
        let _ = slot.tx.send(SlotMsg::Prompt { text, images, msg: msg.id });
    }

    async fn on_component(&self, ctx: Context, c: ComponentInteraction) {
        let id = c.data.custom_id.clone();
        let parts: Vec<&str> = id.split(':').collect();
        if parts.len() < 4 || parts[0] != "ab" {
            return; // the board's own controls
        }
        if c.user.id.get() != self.shared.cfg.owner {
            return;
        }
        let Some(slot) = self.shared.slot(c.channel_id) else { return };
        let (kind, key, arg) = (parts[1], parts[2].to_string(), parts[3].to_string());
        let values: Vec<String> = match &c.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => values.clone(),
            _ => vec![],
        };
        let modal = match kind {
            "pn" => Some(("pn", "Deny with a note", "Why not / what instead?")),
            "lf" => Some(("lf", "Keep planning", "What should change in the plan?")),
            "qt" => Some(("qt", "Answer", "One line per question")),
            "q" if values.iter().any(|v| v == "other") => Some(("qo", "Your answer", "Answer")),
            _ => None,
        };
        if let Some((mk, title, label)) = modal {
            let input = CreateInputText::new(InputTextStyle::Paragraph, label, "t").required(true);
            let m = CreateModal::new(format!("ab:m:{mk}:{key}:{arg}"), title).components(vec![CreateActionRow::InputText(input)]);
            if let Err(e) = c.create_response(&ctx.http, CreateInteractionResponse::Modal(m)).await {
                tracing::warn!("modal: {e}");
            }
            return;
        }
        let _ = c.create_response(&ctx.http, CreateInteractionResponse::Acknowledge).await;
        let ev = match kind {
            "p" | "l" => UiEvent::Button { key, action: arg, msg: c.message.id },
            "q" => UiEvent::Select { key, qi: arg.parse().unwrap_or(0), values, msg: c.message.id },
            _ => return,
        };
        let _ = slot.tx.send(SlotMsg::Ui(ev));
    }

    async fn on_modal(&self, ctx: Context, m: ModalInteraction) {
        let id = m.data.custom_id.clone();
        let parts: Vec<&str> = id.split(':').collect();
        if parts.len() < 5 || parts[0] != "ab" || parts[1] != "m" {
            return;
        }
        if m.user.id.get() != self.shared.cfg.owner {
            return;
        }
        let Some(slot) = self.shared.slot(m.channel_id) else { return };
        let mut text = String::new();
        for row in &m.data.components {
            for comp in &row.components {
                if let ActionRowComponent::InputText(t) = comp {
                    text = t.value.clone().unwrap_or_default();
                }
            }
        }
        let _ = m.create_response(&ctx.http, CreateInteractionResponse::Acknowledge).await;
        let _ = slot.tx.send(SlotMsg::Ui(UiEvent::Modal { kind: parts[2].to_string(), key: parts[3].to_string(), qi: parts[4].parse().unwrap_or(0), text }));
    }
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        tracing::info!("discord: online as {} ({})", ready.user.name, ready.user.id);
        let _ = self.shared.bot_user.set(ready.user.id);
        self.start_slots(&ctx).await;
    }

    async fn message(&self, ctx: Context, msg: Message) {
        self.on_message(ctx, msg).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(c) => commands::handle(&self.shared, &ctx, c).await,
            Interaction::Autocomplete(a) => commands::autocomplete(&self.shared, &ctx, a).await,
            Interaction::Component(c) => self.on_component(ctx, c).await,
            Interaction::Modal(m) => self.on_modal(ctx, m).await,
            _ => {}
        }
    }
}

pub async fn run(cfg: Arc<Config>, mut shutdown: tokio::sync::watch::Receiver<bool>) -> anyhow::Result<()> {
    let store = Arc::new(Store::open(&cfg.state_dir.join("bridge.db"))?);
    let env = Arc::new(crate::sys::user_env());
    let shared = Arc::new(Shared { cfg: cfg.clone(), store, env, slots: RwLock::new(HashMap::new()), bot_user: OnceLock::new(), started: AtomicBool::new(false) });
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    loop {
        let mut client = Client::builder(&cfg.token, intents).event_handler(Handler { shared: shared.clone() }).await?;
        let shards = client.shard_manager.clone();
        tokio::select! {
            r = client.start() => {
                match r {
                    Err(serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents)) => {
                        anyhow::bail!("Discord refused the Message Content intent: enable it for this bot in the Developer Portal (Bot > Privileged Gateway Intents)");
                    }
                    Err(e) => tracing::warn!("gateway: {e}; reconnecting in 15 s"),
                    Ok(()) => tracing::warn!("gateway ended; reconnecting in 15 s"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
            _ = shutdown.changed() => {
                shards.shutdown_all().await;
                return Ok(());
            }
        }
    }
}
