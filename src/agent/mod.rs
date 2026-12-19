//! Common shape of the two CLI drivers. Each driver owns its child process,
//! restarts it (same conversation id) when it dies, and speaks in these events.

pub mod agy;
pub mod claude;

use std::sync::{Arc, RwLock};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Claude,
    Agy,
}

impl Kind {
    pub fn key(self) -> &'static str {
        match self {
            Kind::Claude => "claude",
            Kind::Agy => "agy",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Kind::Claude => "Claude",
            Kind::Agy => "Antigravity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermKind {
    Allow,
    AllowAlways,
    Deny,
}

#[derive(Debug, Clone)]
pub struct PermOption {
    pub id: String,
    pub label: String,
    pub kind: PermKind,
}

#[derive(Debug, Clone)]
pub struct Question {
    pub header: Option<String>,
    pub question: String,
    pub options: Vec<(String, Option<String>)>, // label, description
    pub multi: bool,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// The process is up and its conversation is open.
    Ready,
    Thinking(String),
    Text(String),
    /// A text block ended (a tool call or thinking may follow).
    TextBreak,
    Tool { id: String, title: String, detail: Option<String> },
    ToolDone { id: String, ok: bool },
    /// A plan / todo list update.
    Plan(String),
    Permission { id: String, title: String, detail: String, options: Vec<PermOption> },
    Question { id: String, questions: Vec<Question> },
    PlanReview { id: String, plan: String },
    /// The agent withdrew a request it made (turn interrupted, process died).
    Cancelled { id: String },
    Compaction { trigger: String, pre_tokens: Option<u64>, post_tokens: Option<u64> },
    /// Context size after a compaction, known only at the next API call (Claude).
    ContextAfterCompact(u64),
    /// Shown in the thinking stream (status changes, retries).
    Status(String),
    /// Shown as an embed (rate limits, resume trouble).
    Notice { title: String, body: String, warn: bool },
    AuthRequired(String),
    TurnEnd { stop: String, result_text: Option<String>, footer: Option<String>, error: Option<String> },
    Exited(String),
}

#[derive(Debug, Clone)]
pub struct Image {
    pub mime: String,
    pub b64: String,
}

#[derive(Debug, Clone)]
pub enum PermReply {
    Option(String),
    DenyWithNote(String),
}

#[derive(Debug)]
pub enum AgentCmd {
    Prompt { text: String, images: Vec<Image> },
    Interrupt,
    Permission { id: String, reply: PermReply },
    /// answers in question order
    Answer { id: String, answers: Vec<String> },
    PlanReply { id: String, approve: bool, accept_edits: bool, note: Option<String> },
    SetModel(String),
    SetMode(String),
    SetEffort(String),
    Restart,
}

#[derive(Debug, Clone, Default)]
pub struct AgentInfo {
    pub state: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub effort: Option<String>,
    pub models: Vec<(String, String)>,
    pub modes: Vec<(String, String)>,
    pub efforts: Vec<String>,
    pub commands: Vec<(String, String)>,
    pub context: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub queued: usize,
}

pub type SharedInfo = Arc<RwLock<AgentInfo>>;

pub struct AgentHandle {
    pub cmd: mpsc::UnboundedSender<AgentCmd>,
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    pub info: SharedInfo,
}

pub fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Typical auth failure wording of both CLIs.
pub fn looks_like_auth(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("/login")
        || l.contains("auth login")
        || l.contains("not logged in")
        || l.contains("invalid api key")
        || l.contains("oauth token")
        || l.contains("authentication required")
        || l.contains("auth_required")
        || l.contains("please sign in")
        || l.contains("unauthenticated")
}
