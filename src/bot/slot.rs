//! One channel = one agent = one conversation. The slot task turns agent
//! events into Discord messages: thinking + tool progress in auto-deleting
//! "process" messages, the answer in normal messages, anything that needs the
//! owner (permission, question, plan approval, sign-in) as embeds with a ping.

use super::text::{LIMIT, clen, split_head, trunc};
use super::Shared;
use crate::agent::*;
use crate::store::now;
use serenity::all::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub enum SlotMsg {
    Prompt { text: String, images: Vec<Image>, msg: MessageId },
    Cmd(AgentCmd),
    Ui(UiEvent),
}

pub enum UiEvent {
    /// `ab:p:<key>:<i>` permission option, `ab:l:<key>:<ok|edits>` plan
    Button { key: String, action: String, msg: MessageId },
    /// `ab:q:<key>:<qi>` select
    Select { key: String, qi: usize, values: Vec<String>, msg: MessageId },
    /// modal text: kind `qo` (other answer for qi), `qt` (all answers), `pn` (deny note), `lf` (plan feedback)
    Modal { key: String, kind: String, qi: usize, text: String },
}

pub struct SlotRef {
    pub kind: Kind,
    pub tx: mpsc::UnboundedSender<SlotMsg>,
    pub info: SharedInfo,
    pub auto_approve: Arc<AtomicBool>,
}

enum Entry {
    Think(String),
    Tool { id: String, label: String, ok: Option<bool> },
    Line(String),
}

struct Page {
    entries: Vec<Entry>,
}

enum SegBody {
    Page(Page),
    Text(String),
}

struct Seg {
    msg: Option<MessageId>,
    body: SegBody,
    dirty: bool,
    fails: u32,
}

enum PendingKind {
    Perm { options: Vec<PermOption>, title: String },
    Question { questions: Vec<Question>, answers: Vec<Option<String>> },
    Plan,
}

struct PendingUi {
    req_id: String,
    msg: Option<MessageId>,
    kind: PendingKind,
}

pub struct Slot {
    shared: Arc<Shared>,
    http: Arc<Http>,
    kind: Kind,
    ch: ChannelId,
    segs: Vec<Seg>,
    /// next output starts a new segment (after an embed was posted)
    break_next: bool,
    tools: HashMap<String, usize>,
    inflight: usize,
    last_typing: Instant,
    pending: HashMap<String, PendingUi>,
    next_key: u64,
    info: SharedInfo,
    agent: mpsc::UnboundedSender<AgentCmd>,
    auto_approve: Arc<AtomicBool>,
    last_auth_notice: Option<Instant>,
    last_exit_notice: Option<Instant>,
    /// compaction embed still waiting for its "after" size: (message, description)
    compaction_msg: Option<(MessageId, String)>,
}

fn render_page(p: &Page, ttl: u64) -> String {
    let mut lines: Vec<String> = vec![];
    for e in &p.entries {
        match e {
            Entry::Think(s) => {
                for l in s.lines() {
                    let l = l.trim_end();
                    if !l.trim().is_empty() {
                        lines.push(format!("-# {l}"));
                    }
                }
            }
            Entry::Tool { label, ok, .. } => {
                let icon = match ok {
                    None => "⏳",
                    Some(true) => "✅",
                    Some(false) => "❌",
                };
                lines.push(format!("{icon} {label}"));
            }
            Entry::Line(s) => lines.push(s.clone()),
        }
    }
    if lines.is_empty() {
        lines.push("-# 💭 …".into());
    }
    lines.push(format!("-# ⌛ auto-delete {ttl}s"));
    lines.join("\n")
}

pub fn http_status(e: &serenity::Error) -> Option<(u16, isize)> {
    if let serenity::Error::Http(HttpError::UnsuccessfulRequest(r)) = e {
        return Some((r.status_code.as_u16(), r.error.code));
    }
    None
}

impl Slot {
    pub fn new(shared: Arc<Shared>, http: Arc<Http>, kind: Kind, ch: ChannelId, info: SharedInfo, agent: mpsc::UnboundedSender<AgentCmd>, auto_approve: Arc<AtomicBool>) -> Slot {
        Slot {
            shared,
            http,
            kind,
            ch,
            segs: vec![],
            break_next: false,
            tools: HashMap::new(),
            inflight: 0,
            last_typing: Instant::now() - Duration::from_secs(60),
            pending: HashMap::new(),
            next_key: 1,
            info,
            agent,
            auto_approve,
            last_auth_notice: None,
            last_exit_notice: None,
            compaction_msg: None,
        }
    }

    fn ttl(&self) -> u64 {
        self.shared.cfg.thinking_ttl
    }

    // ---------- segments ----------

    fn cur_page(&mut self) -> usize {
        let need_new = self.break_next || !matches!(self.segs.last(), Some(Seg { body: SegBody::Page(_), .. }));
        if need_new {
            self.break_next = false;
            self.segs.push(Seg { msg: None, body: SegBody::Page(Page { entries: vec![] }), dirty: true, fails: 0 });
        }
        self.segs.len() - 1
    }

    fn fix_overflow(&mut self) {
        let ttl = self.ttl();
        loop {
            let idx = self.segs.len() - 1;
            let SegBody::Page(p) = &mut self.segs[idx].body else { return };
            if clen(&render_page(p, ttl)) <= LIMIT {
                return;
            }
            let last = p.entries.pop().unwrap();
            let base = clen(&render_page(p, ttl));
            let room = LIMIT.saturating_sub(base + 8);
            let moved = match last {
                Entry::Think(s) if room > 80 => {
                    // each line gains "-# ": keep a margin
                    let keep = room.saturating_sub(room / 10 + 10);
                    let (h, t) = split_head(&s, keep.max(40));
                    p.entries.push(Entry::Think(h));
                    Entry::Think(t)
                }
                Entry::Think(s) if p.entries.is_empty() => {
                    let (h, t) = split_head(&s, LIMIT - 200);
                    p.entries.push(Entry::Think(h));
                    Entry::Think(t)
                }
                other => other,
            };
            if let Entry::Tool { id, .. } = &moved {
                self.tools.insert(id.clone(), idx + 1);
            }
            self.segs[idx].dirty = true;
            self.segs.push(Seg { msg: None, body: SegBody::Page(Page { entries: vec![moved] }), dirty: true, fails: 0 });
        }
    }

    fn add_think(&mut self, t: &str) {
        let on_page = !self.break_next && matches!(self.segs.last(), Some(Seg { body: SegBody::Page(_), .. }));
        if t.trim().is_empty() && !on_page {
            return;
        }
        let i = self.cur_page();
        if let SegBody::Page(p) = &mut self.segs[i].body {
            match p.entries.last_mut() {
                Some(Entry::Think(s)) => s.push_str(t),
                _ => p.entries.push(Entry::Think(t.to_string())),
            }
        }
        self.segs[i].dirty = true;
        self.fix_overflow();
    }

    fn add_entry(&mut self, e: Entry) {
        let i = self.cur_page();
        if let Entry::Tool { id, .. } = &e {
            self.tools.insert(id.clone(), i);
        }
        if let SegBody::Page(p) = &mut self.segs[i].body {
            p.entries.push(e);
        }
        self.segs[i].dirty = true;
        self.fix_overflow();
    }

    fn tool_done(&mut self, id: &str, ok: bool) {
        let Some(&i) = self.tools.get(id) else { return };
        if let Some(Seg { body: SegBody::Page(p), dirty, .. }) = self.segs.get_mut(i) {
            for e in &mut p.entries {
                if let Entry::Tool { id: tid, ok: o, .. } = e {
                    if tid == id {
                        *o = Some(ok);
                        *dirty = true;
                    }
                }
            }
        }
    }

    fn add_text(&mut self, t: &str) {
        let need_new = self.break_next || !matches!(self.segs.last(), Some(Seg { body: SegBody::Text(_), .. }));
        if need_new {
            self.break_next = false;
            self.segs.push(Seg { msg: None, body: SegBody::Text(String::new()), dirty: true, fails: 0 });
        }
        let i = self.segs.len() - 1;
        if let SegBody::Text(s) = &mut self.segs[i].body {
            s.push_str(t);
        }
        self.segs[i].dirty = true;
        loop {
            let i = self.segs.len() - 1;
            let SegBody::Text(s) = &mut self.segs[i].body else { break };
            if clen(s) <= LIMIT {
                break;
            }
            let (h, tail) = split_head(s, LIMIT);
            *s = h;
            self.segs.push(Seg { msg: None, body: SegBody::Text(tail), dirty: true, fails: 0 });
        }
    }

    async fn flush(&mut self) {
        let ttl = self.ttl();
        for i in 0..self.segs.len() {
            if !self.segs[i].dirty || self.segs[i].fails > 5 {
                continue;
            }
            let (content, is_page) = match &self.segs[i].body {
                SegBody::Page(p) if p.entries.iter().all(|e| matches!(e, Entry::Think(s) if s.trim().is_empty())) => continue,
                SegBody::Page(p) => (render_page(p, ttl), true),
                SegBody::Text(s) => {
                    if s.trim().is_empty() {
                        continue;
                    }
                    (s.clone(), false)
                }
            };
            let res = match self.segs[i].msg {
                None => self
                    .ch
                    .send_message(&self.http, CreateMessage::new().content(content).allowed_mentions(CreateAllowedMentions::new()))
                    .await
                    .map(|m| m.id),
                Some(id) => self.ch.edit_message(&self.http, id, EditMessage::new().content(content)).await.map(|m| m.id),
            };
            match res {
                Ok(id) => {
                    if is_page && self.segs[i].msg.is_none() {
                        self.shared.store.schedule_delete(self.ch.get(), id.get(), now() + ttl as i64);
                    }
                    self.segs[i].msg = Some(id);
                    self.segs[i].dirty = false;
                }
                Err(e) => {
                    self.segs[i].fails += 1;
                    tracing::warn!("{}: send/edit failed: {e}", self.kind.key());
                }
            }
        }
    }

    fn end_segments(&mut self) {
        let ttl = self.ttl() as i64;
        for s in &self.segs {
            if let (SegBody::Page(_), Some(id)) = (&s.body, s.msg) {
                self.shared.store.schedule_delete(self.ch.get(), id.get(), now() + ttl);
            }
        }
        self.segs.clear();
        self.tools.clear();
        self.break_next = false;
    }

    // ---------- embeds ----------

    async fn post_embed(&mut self, embed: CreateEmbed, components: Vec<CreateActionRow>, ping: bool, ttl: Option<u64>) -> Option<MessageId> {
        self.flush().await;
        self.break_next = true;
        let owner = UserId::new(self.shared.cfg.owner);
        let mut m = CreateMessage::new().embed(embed).components(components);
        if ping {
            m = m.content(format!("<@{owner}>")).allowed_mentions(CreateAllowedMentions::new().users(vec![owner]));
        }
        match self.ch.send_message(&self.http, m).await {
            Ok(msg) => {
                if let Some(t) = ttl {
                    self.shared.store.schedule_delete(self.ch.get(), msg.id.get(), now() + t as i64);
                }
                Some(msg.id)
            }
            Err(e) => {
                tracing::warn!("{}: embed failed: {e}", self.kind.key());
                None
            }
        }
    }

    fn base_embed(&self, title: &str, color: u32) -> CreateEmbed {
        CreateEmbed::new().title(trunc(title, 250)).color(color).author(CreateEmbedAuthor::new(self.kind.name()))
    }

    fn new_key(&mut self) -> String {
        let k = format!("{}{}", &self.kind.key()[..1], self.next_key);
        self.next_key += 1;
        k
    }

    async fn resolve_embed(&mut self, msg: Option<MessageId>, color: u32, status: String) {
        let Some(id) = msg else { return };
        self.shared.store.remove_pending(self.ch.get(), id.get());
        let embed = match self.ch.message(&self.http, id).await {
            Ok(m) => m.embeds.first().cloned().map(CreateEmbed::from).unwrap_or_default(),
            Err(_) => CreateEmbed::new(),
        };
        let embed = embed.color(color).footer(CreateEmbedFooter::new(trunc(&status, 2000)));
        if let Err(e) = self.ch.edit_message(&self.http, id, EditMessage::new().embed(embed).components(vec![])).await {
            tracing::warn!("resolve embed: {e}");
        }
    }

    async fn on_permission(&mut self, id: String, title: String, detail: String, options: Vec<PermOption>) {
        if self.auto_approve.load(Ordering::Relaxed) {
            if let Some(o) = options.iter().find(|o| o.kind == PermKind::Allow).or_else(|| options.iter().find(|o| o.kind == PermKind::AllowAlways)) {
                self.add_entry(Entry::Line(format!("🔓 auto-approved: {}", trunc(&title, 200))));
                self.send_agent(AgentCmd::Permission { id, reply: PermReply::Option(o.id.clone()) });
                return;
            }
        }
        let key = self.new_key();
        let desc = trunc(&format!("**{}**\n{}", title, detail), 4000);
        let embed = self.base_embed(&format!("🔐 {} wants permission", self.kind.name()), 0xFEE75C).description(desc);
        let mut buttons: Vec<CreateButton> = options
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let style = match o.kind {
                    PermKind::Allow => ButtonStyle::Success,
                    PermKind::AllowAlways => ButtonStyle::Primary,
                    PermKind::Deny => ButtonStyle::Danger,
                };
                CreateButton::new(format!("ab:p:{key}:{i}")).label(trunc(&o.label, 80)).style(style)
            })
            .collect();
        if self.kind == Kind::Claude {
            buttons.push(CreateButton::new(format!("ab:pn:{key}:0")).label("Deny with note").style(ButtonStyle::Secondary));
        }
        buttons.truncate(5);
        let msg = self.post_embed(embed, vec![CreateActionRow::Buttons(buttons)], true, None).await;
        if let Some(m) = msg {
            self.shared.store.add_pending(self.ch.get(), m.get());
        }
        self.pending.insert(key, PendingUi { req_id: id, msg, kind: PendingKind::Perm { options, title } });
    }

    async fn on_question(&mut self, id: String, questions: Vec<Question>) {
        let key = self.new_key();
        let mut embed = self.base_embed(&format!("❓ {} asks", self.kind.name()), 0x5865F2);
        let mut rows: Vec<CreateActionRow> = vec![];
        for (qi, q) in questions.iter().enumerate() {
            let mut body = q.question.clone();
            for (label, desc) in &q.options {
                body.push_str(&format!("\n• **{}**{}", label, desc.as_ref().map(|d| format!(": {d}")).unwrap_or_default()));
            }
            let name = q.header.clone().unwrap_or_else(|| format!("Question {}", qi + 1));
            embed = embed.field(trunc(&name, 250), trunc(&body, 1000), false);
            if qi < 4 {
                let mut opts: Vec<CreateSelectMenuOption> = q
                    .options
                    .iter()
                    .enumerate()
                    .take(24)
                    .map(|(oi, (label, desc))| {
                        let mut o = CreateSelectMenuOption::new(trunc(label, 100), oi.to_string());
                        if let Some(d) = desc {
                            o = o.description(trunc(d, 100));
                        }
                        o
                    })
                    .collect();
                opts.push(CreateSelectMenuOption::new("Other… (type an answer)", "other"));
                let n = opts.len() as u8;
                let menu = CreateSelectMenu::new(format!("ab:q:{key}:{qi}"), CreateSelectMenuKind::String { options: opts })
                    .placeholder(trunc(&q.question, 150))
                    .min_values(1)
                    .max_values(if q.multi { n } else { 1 });
                rows.push(CreateActionRow::SelectMenu(menu));
            }
        }
        rows.push(CreateActionRow::Buttons(vec![CreateButton::new(format!("ab:qt:{key}:0")).label("✍ Type answers").style(ButtonStyle::Secondary)]));
        let msg = self.post_embed(embed, rows, true, None).await;
        if let Some(m) = msg {
            self.shared.store.add_pending(self.ch.get(), m.get());
        }
        let n = questions.len();
        self.pending.insert(key, PendingUi { req_id: id, msg, kind: PendingKind::Question { questions, answers: vec![None; n] } });
    }

    async fn on_plan(&mut self, id: String, plan: String) {
        let key = self.new_key();
        let embed = self.base_embed("📋 Plan ready for review", 0x5865F2).description(trunc(&plan, 4000));
        let row = CreateActionRow::Buttons(vec![
            CreateButton::new(format!("ab:l:{key}:ok")).label("Approve").style(ButtonStyle::Success),
            CreateButton::new(format!("ab:l:{key}:edits")).label("Approve + accept edits").style(ButtonStyle::Primary),
            CreateButton::new(format!("ab:lf:{key}:0")).label("Keep planning…").style(ButtonStyle::Secondary),
        ]);
        let msg = self.post_embed(embed, vec![row], true, None).await;
        if let Some(m) = msg {
            self.shared.store.add_pending(self.ch.get(), m.get());
        }
        self.pending.insert(key, PendingUi { req_id: id, msg, kind: PendingKind::Plan });
    }

    fn send_agent(&self, c: AgentCmd) {
        let _ = self.agent.send(c);
    }

    async fn finish_question(&mut self, key: &str) {
        let Some(p) = self.pending.get(key) else { return };
        let PendingKind::Question { questions, answers } = &p.kind else { return };
        if answers.iter().any(Option::is_none) {
            return;
        }
        let answers: Vec<String> = answers.iter().map(|a| a.clone().unwrap_or_default()).collect();
        let questions = questions.clone();
        let summary = questions.iter().zip(&answers).map(|(q, a)| format!("{} → {}", trunc(&q.question, 80), a)).collect::<Vec<_>>().join("\n");
        let p = self.pending.remove(key).unwrap();
        let text_answers = if self.kind == Kind::Agy {
            // agy reads the answer as a normal prompt
            questions.iter().zip(&answers).map(|(q, a)| format!("Answer to \"{}\": {}", q.question, a)).collect()
        } else {
            answers
        };
        if self.kind == Kind::Agy {
            self.inflight += 1;
        }
        self.send_agent(AgentCmd::Answer { id: p.req_id, answers: text_answers });
        self.resolve_embed(p.msg, 0x57F287, format!("Answered:\n{summary}")).await;
    }

    async fn on_ui(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Button { key, action, msg } => {
                let Some(p) = self.pending.get(&key) else {
                    self.resolve_embed(Some(msg), 0x99AAB5, "Expired".into()).await;
                    return;
                };
                match &p.kind {
                    PendingKind::Perm { options, title } => {
                        let Some(o) = action.parse::<usize>().ok().and_then(|i| options.get(i)).cloned() else { return };
                        let title = title.clone();
                        let p = self.pending.remove(&key).unwrap();
                        self.send_agent(AgentCmd::Permission { id: p.req_id, reply: PermReply::Option(o.id.clone()) });
                        let color = if o.kind == PermKind::Deny { 0xED4245 } else { 0x57F287 };
                        self.resolve_embed(p.msg, color, format!("{}: {}", o.label, trunc(&title, 200))).await;
                    }
                    PendingKind::Plan => {
                        let p = self.pending.remove(&key).unwrap();
                        let edits = action == "edits";
                        self.send_agent(AgentCmd::PlanReply { id: p.req_id, approve: true, accept_edits: edits, note: None });
                        self.resolve_embed(p.msg, 0x57F287, if edits { "Approved, edits auto-accepted".into() } else { "Approved".into() }).await;
                    }
                    PendingKind::Question { .. } => {}
                }
            }
            UiEvent::Select { key, qi, values, msg } => {
                let Some(p) = self.pending.get_mut(&key) else {
                    self.resolve_embed(Some(msg), 0x99AAB5, "Expired".into()).await;
                    return;
                };
                if let PendingKind::Question { questions, answers } = &mut p.kind {
                    if let Some(q) = questions.get(qi) {
                        let labels: Vec<String> = values.iter().filter_map(|v| v.parse::<usize>().ok()).filter_map(|i| q.options.get(i).map(|o| o.0.clone())).collect();
                        if !labels.is_empty() {
                            answers[qi] = Some(labels.join(", "));
                        }
                    }
                }
                self.finish_question(&key).await;
            }
            UiEvent::Modal { key, kind, qi, text } => {
                let Some(p) = self.pending.get_mut(&key) else { return };
                match (kind.as_str(), &mut p.kind) {
                    ("qo", PendingKind::Question { answers, .. }) => {
                        if let Some(a) = answers.get_mut(qi) {
                            *a = Some(text);
                        }
                        self.finish_question(&key).await;
                    }
                    ("qt", PendingKind::Question { answers, .. }) => {
                        let parts: Vec<&str> = text.split('\n').collect();
                        let n = answers.len();
                        for (i, a) in answers.iter_mut().enumerate() {
                            if n == 1 {
                                *a = Some(text.clone());
                            } else {
                                *a = Some(parts.get(i).map(|s| s.trim().to_string()).unwrap_or_default());
                            }
                        }
                        self.finish_question(&key).await;
                    }
                    ("pn", PendingKind::Perm { title, .. }) => {
                        let title = title.clone();
                        let p = self.pending.remove(&key).unwrap();
                        self.send_agent(AgentCmd::Permission { id: p.req_id, reply: PermReply::DenyWithNote(text.clone()) });
                        self.resolve_embed(p.msg, 0xED4245, format!("Denied: {}\nNote: {}", trunc(&title, 200), trunc(&text, 500))).await;
                    }
                    ("lf", PendingKind::Plan) => {
                        let p = self.pending.remove(&key).unwrap();
                        self.send_agent(AgentCmd::PlanReply { id: p.req_id, approve: false, accept_edits: false, note: Some(text.clone()) });
                        self.resolve_embed(p.msg, 0xFEE75C, format!("Keep planning: {}", trunc(&text, 500))).await;
                    }
                    _ => {}
                }
            }
        }
    }

    async fn expire_all_pending(&mut self, why: &str) {
        let all: Vec<(String, PendingUi)> = self.pending.drain().collect();
        for (_, p) in all {
            self.resolve_embed(p.msg, 0x99AAB5, why.to_string()).await;
        }
    }

    async fn on_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Ready => {}
            AgentEvent::Thinking(t) => self.add_think(&t),
            AgentEvent::Text(t) => self.add_text(&t),
            AgentEvent::TextBreak => {
                if let Some(Seg { body: SegBody::Text(s), .. }) = self.segs.last_mut() {
                    if !s.ends_with("\n\n") {
                        s.push_str("\n\n");
                    }
                }
            }
            AgentEvent::Tool { id, title, detail } => {
                let label = match detail {
                    Some(d) if !d.is_empty() => format!("`{}` {}", trunc(&title, 60), trunc(&d.replace('`', "'"), 180)),
                    _ => format!("`{}`", trunc(&title, 60)),
                };
                self.add_entry(Entry::Tool { id, label, ok: None });
            }
            AgentEvent::ToolDone { id, ok } => self.tool_done(&id, ok),
            AgentEvent::Plan(p) => {
                let body = p.lines().map(|l| format!("-# {l}")).collect::<Vec<_>>().join("\n");
                self.add_entry(Entry::Line(format!("📝 **Plan**\n{}", trunc(&body, 1500))));
            }
            AgentEvent::Status(s) => self.add_entry(Entry::Line(format!("ℹ️ {}", trunc(&s, 300)))),
            AgentEvent::Permission { id, title, detail, options } => self.on_permission(id, title, detail, options).await,
            AgentEvent::Question { id, questions } => self.on_question(id, questions).await,
            AgentEvent::PlanReview { id, plan } => self.on_plan(id, plan).await,
            AgentEvent::Cancelled { id } => {
                if let Some(k) = self.pending.iter().find(|(_, p)| p.req_id == id).map(|(k, _)| k.clone()) {
                    let p = self.pending.remove(&k).unwrap();
                    self.resolve_embed(p.msg, 0x99AAB5, "Withdrawn by the agent".into()).await;
                }
            }
            AgentEvent::Compaction { trigger, pre_tokens, post_tokens } => {
                let k = |n: u64| format!("{:.0}k", n as f64 / 1000.0);
                let body = match (pre_tokens, post_tokens) {
                    (Some(a), Some(b)) => format!("Trigger: {trigger} · context {} → {}", k(a), k(b)),
                    (Some(a), None) => format!("Trigger: {trigger} · context {} → (shown after the next reply)", k(a)),
                    _ => format!("Trigger: {trigger}"),
                };
                let e = self.base_embed("🗜 Conversation compacted", 0x5865F2).description(body.clone()).footer(CreateEmbedFooter::new("Same conversation id; older turns are now a summary."));
                let id = self.post_embed(e, vec![], false, None).await;
                self.compaction_msg = match (id, pre_tokens, post_tokens) {
                    (Some(id), Some(_), None) => Some((id, body)),
                    _ => None,
                };
            }
            AgentEvent::ContextAfterCompact(n) => {
                if let Some((id, body)) = self.compaction_msg.take() {
                    let body = body.replace("(shown after the next reply)", &format!("{:.0}k", n as f64 / 1000.0));
                    let e = self.base_embed("🗜 Conversation compacted", 0x5865F2).description(body).footer(CreateEmbedFooter::new("Same conversation id; older turns are now a summary."));
                    if let Err(err) = self.ch.edit_message(&self.http, id, EditMessage::new().embed(e)).await {
                        tracing::warn!("compaction edit: {err}");
                    }
                }
            }
            AgentEvent::Notice { title, body, warn } => {
                let ttl = self.shared.cfg.notice_ttl;
                let e = self
                    .base_embed(&title, if warn { 0xF0B232 } else { 0x5865F2 })
                    .description(trunc(&body, 4000))
                    .footer(CreateEmbedFooter::new(format!("auto-delete {ttl}s")));
                self.post_embed(e, vec![], false, Some(ttl)).await;
            }
            AgentEvent::AuthRequired(detail) => {
                if self.last_auth_notice.map(|t| t.elapsed() < Duration::from_secs(600)).unwrap_or(false) {
                    return;
                }
                self.last_auth_notice = Some(Instant::now());
                let ttl = self.shared.cfg.notice_ttl;
                let how = match self.kind {
                    Kind::Claude => "Run `claude auth login` in a terminal on the PC, then `/restart` here.",
                    Kind::Agy => "Run `agy login` in a terminal on the PC, then `/restart` here.",
                };
                let e = self
                    .base_embed(&format!("🔑 {} is not logged in on the PC", self.kind.name()), 0xED4245)
                    .description(format!("{how}\n```\n{}\n```", trunc(&detail, 1500)))
                    .footer(CreateEmbedFooter::new(format!("auto-delete {ttl}s")));
                self.post_embed(e, vec![], true, Some(ttl)).await;
            }
            AgentEvent::TurnEnd { stop, result_text, footer, error } => {
                self.inflight = self.inflight.saturating_sub(1);
                if let Some(t) = result_text.filter(|t| !t.trim().is_empty()) {
                    if error.is_none() {
                        self.add_text(&t);
                    }
                }
                if matches!(stop.as_str(), "cancelled" | "interrupted") {
                    self.add_entry(Entry::Line("⏹ Interrupted".into()));
                }
                if let Some(Seg { body: SegBody::Text(s), .. }) = self.segs.last_mut() {
                    let t = s.trim_end().len();
                    s.truncate(t);
                }
                if let Some(f) = footer {
                    let line = format!("\n-# {}", f);
                    match self.segs.last_mut() {
                        Some(Seg { body: SegBody::Text(s), dirty, .. }) if clen(s) + clen(&line) <= 2000 => {
                            s.push_str(&line);
                            *dirty = true;
                        }
                        _ => {
                            self.break_next = false;
                            self.add_text(&format!("-# {}", f));
                        }
                    }
                }
                self.flush().await;
                self.end_segments();
                if let Some(err) = error {
                    let e = self.base_embed("⚠️ Turn ended with an error", 0xED4245).description(format!("```\n{}\n```", trunc(&err, 3500)));
                    self.post_embed(e, vec![], false, None).await;
                    self.break_next = false;
                }
            }
            AgentEvent::Exited(msg) => {
                self.expire_all_pending("Expired: the agent process restarted").await;
                // a crash loop should not flood the channel
                if self.last_exit_notice.map(|t| t.elapsed() < Duration::from_secs(300)).unwrap_or(false) {
                    return;
                }
                self.last_exit_notice = Some(Instant::now());
                let ttl = self.shared.cfg.notice_ttl;
                let e = self
                    .base_embed(&format!("{} process restarted", self.kind.name()), 0xF0B232)
                    .description(trunc(&msg, 1500))
                    .footer(CreateEmbedFooter::new(format!("auto-delete {ttl}s")));
                self.post_embed(e, vec![], false, Some(ttl)).await;
            }
        }
    }

    async fn on_prompt(&mut self, text: String, images: Vec<Image>, msg: MessageId) {
        if self.inflight > 0 {
            let _ = self.ch.create_reaction(&self.http, msg, ReactionType::Unicode("⏳".into())).await;
        }
        self.inflight += 1;
        self.send_agent(AgentCmd::Prompt { text, images });
    }

    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<SlotMsg>, mut events: mpsc::UnboundedReceiver<AgentEvent>) {
        // embeds that waited for a click before a restart can never be answered now
        for m in self.shared.store.take_pending(self.ch.get()) {
            self.resolve_embed(Some(MessageId::new(m)), 0x99AAB5, "Expired: the bridge restarted".into()).await;
        }
        let mut tick = tokio::time::interval(Duration::from_millis(1300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                ev = events.recv() => {
                    let Some(ev) = ev else { return };
                    self.on_event(ev).await;
                }
                m = rx.recv() => {
                    let Some(m) = m else { return };
                    match m {
                        SlotMsg::Prompt { text, images, msg } => self.on_prompt(text, images, msg).await,
                        SlotMsg::Cmd(c) => {
                            if matches!(c, AgentCmd::Interrupt) { self.inflight = self.inflight.min(1); }
                            if matches!(c, AgentCmd::Restart | AgentCmd::SetEffort(_)) && self.kind == Kind::Claude || matches!(c, AgentCmd::Restart) {
                                self.expire_all_pending("Expired: the agent process restarted").await;
                            }
                            self.send_agent(c);
                        }
                        SlotMsg::Ui(u) => self.on_ui(u).await,
                    }
                }
                _ = tick.tick() => {
                    self.flush().await;
                    let busy = self.info.read().unwrap().state == "busy";
                    if (self.inflight > 0 || busy) && self.last_typing.elapsed() > Duration::from_secs(8) {
                        self.last_typing = Instant::now();
                        let _ = self.ch.broadcast_typing(&self.http).await;
                    }
                }
            }
        }
    }
}
