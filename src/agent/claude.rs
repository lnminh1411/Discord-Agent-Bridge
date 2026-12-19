//! Claude Code CLI driver: one long-lived `claude -p` with stream-json in and
//! out and the SDK control protocol (`--permission-prompt-tool stdio`), so tool
//! permissions, AskUserQuestion and ExitPlanMode arrive as `can_use_tool`
//! requests. The conversation id is fixed: `--session-id` once, `--resume` after.

use super::*;
use crate::config::Config;
use crate::store::Store;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};

const MODES: [(&str, &str); 5] = [
    ("default", "Ask before edits and commands"),
    ("acceptEdits", "Accept file edits without asking"),
    ("auto", "Auto mode: classifier approves safe actions"),
    ("plan", "Plan mode: read-only until a plan is approved"),
    ("bypassPermissions", "Skip all permission prompts"),
];
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const MODELS: [(&str, &str); 6] = [
    ("default", "Account default"),
    ("opus", "Opus (latest)"),
    ("sonnet", "Sonnet (latest)"),
    ("haiku", "Haiku (latest)"),
    ("opus[1m]", "Opus, 1M context"),
    ("fable", "Fable (latest)"),
];

struct PendingCtl {
    tool: String,
    input: Value,
    suggestions: Value,
}

pub fn spawn(cfg: Arc<Config>, store: Arc<Store>, env: Arc<HashMap<String, String>>) -> AgentHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let info: SharedInfo = Arc::new(RwLock::new(AgentInfo {
        state: "starting".into(),
        models: MODELS.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
        modes: MODES.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
        efforts: EFFORTS.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }));
    tokio::spawn(run(cfg, store, env, cmd_rx, ev_tx, info.clone()));
    AgentHandle { cmd: cmd_tx, events: ev_rx, info }
}

fn tool_title(name: &str, input: &Value) -> (String, Option<String>) {
    let s = |k: &str| input.get(k).and_then(Value::as_str).map(str::to_string);
    let detail = match name {
        "Bash" | "PowerShell" => s("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => s("file_path").or_else(|| s("notebook_path")),
        "Grep" | "Glob" => s("pattern"),
        "WebFetch" => s("url"),
        "WebSearch" => s("query"),
        "Task" | "Agent" => s("description"),
        "Skill" => s("skill"),
        "TodoWrite" => Some("todo list".into()),
        _ => input.as_object().and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string))),
    };
    (name.to_string(), detail.map(|d| short(&d.replace('\n', " "), 160)))
}

fn perm_detail(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "Bash" | "PowerShell" => format!("```\n{}\n```", short(&s("command"), 3000)),
        "Write" => format!("`{}`\n```\n{}\n```", s("file_path"), short(&s("content"), 2500)),
        "Edit" => format!(
            "`{}`\n```diff\n{}\n{}\n```",
            s("file_path"),
            short(&s("old_string"), 1200).lines().map(|l| format!("- {l}")).collect::<Vec<_>>().join("\n"),
            short(&s("new_string"), 1200).lines().map(|l| format!("+ {l}")).collect::<Vec<_>>().join("\n"),
        ),
        _ => format!("```json\n{}\n```", short(&serde_json::to_string_pretty(input).unwrap_or_default(), 3000)),
    }
}

fn parse_questions(input: &Value) -> Vec<Question> {
    input
        .get("questions")
        .and_then(Value::as_array)
        .map(|qs| {
            qs.iter()
                .map(|q| Question {
                    header: q.get("header").and_then(Value::as_str).map(str::to_string),
                    question: q.get("question").and_then(Value::as_str).unwrap_or("?").to_string(),
                    options: q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|os| {
                            os.iter()
                                .map(|o| match o {
                                    Value::String(s) => (s.clone(), None),
                                    _ => (
                                        o.get("label").and_then(Value::as_str).unwrap_or("?").to_string(),
                                        o.get("description").and_then(Value::as_str).map(str::to_string),
                                    ),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    multi: q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

async fn write_line(stdin: &mut ChildStdin, v: &Value) -> std::io::Result<()> {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    stdin.write_all(s.as_bytes()).await?;
    stdin.flush().await
}

async fn run(
    cfg: Arc<Config>,
    store: Arc<Store>,
    env: Arc<HashMap<String, String>>,
    mut cmd_rx: mpsc::UnboundedReceiver<AgentCmd>,
    ev: mpsc::UnboundedSender<AgentEvent>,
    info: SharedInfo,
) {
    let mut backoff = 3u64;
    let mut queue: std::collections::VecDeque<AgentCmd> = Default::default();
    loop {
        let sid = match store.get("claude.session") {
            Some(s) => s,
            None => {
                let s = uuid::Uuid::new_v4().to_string();
                store.set("claude.session", &s);
                s
            }
        };
        let started = store.get("claude.started").as_deref() == Some("1");
        let mut args: Vec<String> = vec![
            "-p".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--include-partial-messages".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
            "--allow-dangerously-skip-permissions".into(),
        ];
        if started {
            args.extend(["--resume".into(), sid.clone()]);
        } else {
            args.extend(["--session-id".into(), sid.clone()]);
        }
        for d in &cfg.add_dirs {
            args.extend(["--add-dir".into(), d.clone()]);
        }
        if let Some(m) = store.get("claude.model").filter(|m| m != "default") {
            args.extend(["--model".into(), m]);
        }
        if let Some(m) = store.get("claude.mode") {
            args.extend(["--permission-mode".into(), m]);
        }
        if let Some(e) = store.get("claude.effort") {
            args.extend(["--effort".into(), e]);
        }
        {
            let mut i = info.write().unwrap();
            i.state = "starting".into();
            i.session_id = Some(sid.clone());
            i.effort = store.get("claude.effort");
        }
        tracing::info!("claude: starting ({}), session {sid}", if started { "resume" } else { "new" });
        let mut cmd = Command::new(&cfg.claude_exe);
        cmd.args(&args)
            .current_dir(&cfg.workdir)
            .env_clear()
            .envs(env.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(crate::sys::CREATE_NO_WINDOW);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = ev.send(AgentEvent::Exited(format!("could not start {}: {e}", cfg.claude_exe.display())));
                info.write().unwrap().state = "down".into();
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(120);
                continue;
            }
        };
        info.write().unwrap().pid = child.id();
        let mut stdin = child.stdin.take().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let err_tail = Arc::new(std::sync::Mutex::new(String::new()));
        {
            let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
            let tail = err_tail.clone();
            tokio::spawn(async move {
                while let Ok(Some(l)) = err.next_line().await {
                    tracing::debug!("claude stderr: {l}");
                    let mut t = tail.lock().unwrap();
                    t.push_str(&l);
                    t.push('\n');
                    if t.len() > 4000 {
                        let cut = t.len() - 4000;
                        let cut = (cut..t.len()).find(|&i| t.is_char_boundary(i)).unwrap_or(0);
                        t.drain(..cut);
                    }
                }
            });
        }
        let t0 = Instant::now();
        let mut next_req = 0u64;
        let _ = write_line(&mut stdin, &json!({"type":"control_request","request_id":"br-init","request":{"subtype":"initialize"}})).await;
        let mut pending: HashMap<String, PendingCtl> = HashMap::new();
        let mut busy = false;
        let mut got_output = false;
        let mut block_kind: HashMap<u64, String> = HashMap::new();
        let mut restart_requested = false;
        let mut turn_text = false;
        let mut last_ctx: u64 = 0;
        let mut after_compact = false;
        let _ = ev.send(AgentEvent::Ready);
        info.write().unwrap().state = "idle".into();

        loop {
            // feed queued prompts when idle
            if !busy {
                if let Some(AgentCmd::Prompt { text, images }) = queue.pop_front() {
                    let content = if images.is_empty() {
                        json!(text)
                    } else {
                        let mut parts: Vec<Value> = images
                            .iter()
                            .map(|im| json!({"type":"image","source":{"type":"base64","media_type":im.mime,"data":im.b64}}))
                            .collect();
                        parts.push(json!({"type":"text","text":text}));
                        Value::Array(parts)
                    };
                    if write_line(&mut stdin, &json!({"type":"user","message":{"role":"user","content":content}})).await.is_err() {
                        break;
                    }
                    busy = true;
                    turn_text = false;
                    let mut i = info.write().unwrap();
                    i.state = "busy".into();
                    i.queued = queue.len();
                }
            }
            tokio::select! {
                line = out.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
                    got_output = true;
                    let ty = m.get("type").and_then(Value::as_str).unwrap_or("");
                    // subagent traffic stays inside the subagent
                    if m.get("parent_tool_use_id").map(|v| !v.is_null()).unwrap_or(false) { continue; }
                    match ty {
                        "system" => {
                            let sub = m.get("subtype").and_then(Value::as_str).unwrap_or("");
                            match sub {
                                "init" => {
                                    let got = m.get("session_id").and_then(Value::as_str).unwrap_or("").to_string();
                                    if !got.is_empty() && got != sid {
                                        tracing::warn!("claude: session id changed {sid} -> {got}; following it");
                                        store.set("claude.session", &got);
                                        let _ = ev.send(AgentEvent::Notice { title: "Conversation id changed".into(), body: format!("Claude reported session `{got}` instead of `{sid}`. The bridge follows the new id.").into(), warn: true });
                                    }
                                    store.set("claude.started", "1");
                                    let mut i = info.write().unwrap();
                                    i.model = m.get("model").and_then(Value::as_str).map(str::to_string);
                                    i.mode = m.get("permissionMode").and_then(Value::as_str).map(str::to_string);
                                    if let Some(cmds) = m.get("slash_commands").and_then(Value::as_array) {
                                        if i.commands.is_empty() {
                                            i.commands = cmds.iter().filter_map(Value::as_str).map(|c| (c.to_string(), String::new())).collect();
                                        }
                                    }
                                }
                                "compact_boundary" => {
                                    let meta = m.get("compact_metadata");
                                    let trigger = meta.and_then(|x| x.get("trigger")).and_then(Value::as_str).unwrap_or("auto").to_string();
                                    let pre = meta.and_then(|x| x.get("pre_tokens")).and_then(Value::as_u64);
                                    let post = meta.and_then(|x| x.get("post_tokens")).and_then(Value::as_u64);
                                    // the size after is known only at the next API call; the slot edits it in then
                                    after_compact = post.is_none();
                                    last_ctx = post.unwrap_or(0);
                                    let _ = ev.send(AgentEvent::Compaction { trigger, pre_tokens: pre, post_tokens: post });
                                }
                                "status" => {
                                    if let Some(s) = m.get("status").and_then(Value::as_str) {
                                        if s == "compacting" { let _ = ev.send(AgentEvent::Status("Compacting conversation…".into())); }
                                    }
                                }
                                "api_retry" | "api_error" => {
                                    let attempt = m.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                                    let why = m.get("error").map(|e| short(&e.to_string(), 200)).unwrap_or_default();
                                    let _ = ev.send(AgentEvent::Status(format!("API retry {attempt}: {why}")));
                                }
                                "hook_started" | "hook_response" | "task_summary" | "post_turn_summary" | "task_started" | "task_notification" | "task_progress" => {}
                                other => tracing::debug!("claude system/{other}: {}", short(&line, 400)),
                            }
                        }
                        "stream_event" => {
                            let e = &m["event"];
                            match e.get("type").and_then(Value::as_str).unwrap_or("") {
                                "content_block_start" => {
                                    let idx = e.get("index").and_then(Value::as_u64).unwrap_or(0);
                                    let k = e["content_block"].get("type").and_then(Value::as_str).unwrap_or("").to_string();
                                    block_kind.insert(idx, k);
                                }
                                "content_block_delta" => {
                                    let d = &e["delta"];
                                    match d.get("type").and_then(Value::as_str).unwrap_or("") {
                                        "thinking_delta" => if let Some(t) = d.get("thinking").and_then(Value::as_str) { let _ = ev.send(AgentEvent::Thinking(t.to_string())); },
                                        "text_delta" => if let Some(t) = d.get("text").and_then(Value::as_str) { turn_text = true; let _ = ev.send(AgentEvent::Text(t.to_string())); },
                                        _ => {}
                                    }
                                }
                                "content_block_stop" => {
                                    let idx = e.get("index").and_then(Value::as_u64).unwrap_or(0);
                                    match block_kind.remove(&idx).as_deref() {
                                        Some("text") => { let _ = ev.send(AgentEvent::TextBreak); }
                                        Some("thinking") => { let _ = ev.send(AgentEvent::Thinking("\n\n".into())); }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                        "assistant" => {
                            let u = &m["message"]["usage"];
                            let c = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|k| u.get(*k).and_then(Value::as_u64)).sum::<u64>();
                            if c > 0 {
                                last_ctx = c;
                                if after_compact {
                                    after_compact = false;
                                    let _ = ev.send(AgentEvent::ContextAfterCompact(c));
                                }
                            }
                            if let Some(blocks) = m["message"]["content"].as_array() {
                                for b in blocks {
                                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                                        let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                                        let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                        if name == "TodoWrite" {
                                            if let Some(todos) = b["input"]["todos"].as_array() {
                                                let plan = todos.iter().map(|t| {
                                                    let mark = match t.get("status").and_then(Value::as_str) { Some("completed") => "☑", Some("in_progress") => "▶", _ => "☐" };
                                                    format!("{mark} {}", t.get("content").and_then(Value::as_str).unwrap_or(""))
                                                }).collect::<Vec<_>>().join("\n");
                                                let _ = ev.send(AgentEvent::Plan(plan));
                                            }
                                            continue;
                                        }
                                        let (title, detail) = tool_title(name, &b["input"]);
                                        let _ = ev.send(AgentEvent::Tool { id, title, detail });
                                    }
                                }
                            }
                        }
                        "user" => {
                            if let Some(blocks) = m["message"]["content"].as_array() {
                                for b in blocks {
                                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                                        let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string();
                                        let ok = !b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                        let _ = ev.send(AgentEvent::ToolDone { id, ok });
                                    }
                                }
                            }
                        }
                        "rate_limit_event" => {
                            let r = &m["rate_limit_info"];
                            let status = r.get("status").and_then(Value::as_str).unwrap_or("allowed");
                            if status != "allowed" {
                                let kind = r.get("rateLimitType").and_then(Value::as_str).unwrap_or("usage");
                                let reset = r.get("resetsAt").and_then(Value::as_i64).map(|t| format!(" Resets <t:{t}:R>.")).unwrap_or_default();
                                let _ = ev.send(AgentEvent::Notice { title: "Claude rate limit".into(), body: format!("{kind}: {status}.{reset}"), warn: status != "allowed_warning" });
                            }
                        }
                        "result" => {
                            busy = false;
                            let sub = m.get("subtype").and_then(Value::as_str).unwrap_or("success").to_string();
                            let is_err = m.get("is_error").and_then(Value::as_bool).unwrap_or(false) || sub != "success";
                            let text = m.get("result").and_then(Value::as_str).map(str::to_string);
                            if is_err && text.as_deref().map(looks_like_auth).unwrap_or(false) {
                                info.write().unwrap().state = "signed out".into();
                                let _ = ev.send(AgentEvent::AuthRequired(text.clone().unwrap_or_default()));
                            }
                            let u = &m["usage"];
                            let ctx_tokens = last_ctx;
                            let outp = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                            let cost = m.get("total_cost_usd").and_then(Value::as_f64);
                            let secs = m.get("duration_ms").and_then(Value::as_u64).unwrap_or(0) as f64 / 1000.0;
                            let model = info.read().unwrap().model.clone().unwrap_or_default();
                            let mut footer = if ctx_tokens > 0 { format!("{model} · ctx {} · {} out · {secs:.0} s", fmt_tokens(ctx_tokens), fmt_tokens(outp)) } else { format!("{model} · {} out · {secs:.0} s", fmt_tokens(outp)) };
                            if let Some(c) = cost { footer.push_str(&format!(" · ${c:.2}")); }
                            {
                                let mut i = info.write().unwrap();
                                if ctx_tokens > 0 { i.context = Some(format!("{} tokens", fmt_tokens(ctx_tokens))); }
                                if i.state == "busy" { i.state = "idle".into(); }
                            }
                            let _ = ev.send(AgentEvent::TurnEnd {
                                stop: sub.clone(),
                                result_text: if turn_text { None } else { text.clone() },
                                footer: Some(footer),
                                error: if is_err { Some(text.unwrap_or(sub)) } else { None },
                            });
                        }
                        "control_request" => {
                            let rid = m.get("request_id").and_then(Value::as_str).unwrap_or("").to_string();
                            let req = &m["request"];
                            if req.get("subtype").and_then(Value::as_str) == Some("can_use_tool") {
                                let tool = req.get("tool_name").and_then(Value::as_str).unwrap_or("tool").to_string();
                                let input = req.get("input").cloned().unwrap_or(json!({}));
                                let suggestions = req.get("permission_suggestions").cloned().unwrap_or(Value::Null);
                                match tool.as_str() {
                                    "AskUserQuestion" => { let _ = ev.send(AgentEvent::Question { id: rid.clone(), questions: parse_questions(&input) }); }
                                    "ExitPlanMode" => { let _ = ev.send(AgentEvent::PlanReview { id: rid.clone(), plan: input.get("plan").and_then(Value::as_str).unwrap_or("").to_string() }); }
                                    _ => {
                                        let mut options = vec![PermOption { id: "allow".into(), label: "Allow".into(), kind: PermKind::Allow }];
                                        if suggestions.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                                            options.push(PermOption { id: "always".into(), label: "Always allow".into(), kind: PermKind::AllowAlways });
                                        }
                                        options.push(PermOption { id: "deny".into(), label: "Deny".into(), kind: PermKind::Deny });
                                        let (t, d) = tool_title(&tool, &input);
                                        let title = match d { Some(d) if tool != "Bash" => format!("{t}: {}", short(&d, 200)), _ => t };
                                        let _ = ev.send(AgentEvent::Permission { id: rid.clone(), title, detail: perm_detail(&tool, &input), options });
                                    }
                                }
                                pending.insert(rid, PendingCtl { tool, input, suggestions });
                            } else {
                                let _ = write_line(&mut stdin, &json!({"type":"control_response","response":{"subtype":"error","request_id":rid,"error":"unsupported by bridge"}})).await;
                            }
                        }
                        "control_cancel_request" => {
                            if let Some(rid) = m.get("request_id").and_then(Value::as_str) {
                                pending.remove(rid);
                                let _ = ev.send(AgentEvent::Cancelled { id: rid.to_string() });
                            }
                        }
                        "control_response" => {
                            let r = &m["response"];
                            if r.get("request_id").and_then(Value::as_str) == Some("br-init") {
                                let resp = &r["response"];
                                let mut i = info.write().unwrap();
                                if let Some(cmds) = resp.get("commands").and_then(Value::as_array) {
                                    i.commands = cmds.iter().filter_map(|c| {
                                        let n = c.get("name").and_then(Value::as_str)?;
                                        let d = c.get("description").and_then(Value::as_str).unwrap_or("");
                                        Some((n.to_string(), d.to_string()))
                                    }).collect();
                                }
                                if let Some(ms) = resp.get("models").and_then(Value::as_array) {
                                    let list: Vec<(String, String)> = ms.iter().filter_map(|x| {
                                        let v = x.get("value").and_then(Value::as_str)?;
                                        let n = x.get("displayName").or_else(|| x.get("description")).and_then(Value::as_str).unwrap_or(v);
                                        Some((v.to_string(), n.to_string()))
                                    }).collect();
                                    if !list.is_empty() { i.models = list; }
                                }
                            } else if r.get("subtype").and_then(Value::as_str) == Some("error") {
                                let msg = r.get("error").and_then(Value::as_str).unwrap_or("error").to_string();
                                let _ = ev.send(AgentEvent::Status(format!("control request failed: {}", short(&msg, 200))));
                            }
                        }
                        _ => {}
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return };
                    next_req += 1;
                    let ctl = |sub: Value| json!({"type":"control_request","request_id":format!("br-{next_req}"),"request":sub});
                    let res = match cmd {
                        p @ AgentCmd::Prompt { .. } => {
                            queue.push_back(p);
                            info.write().unwrap().queued = queue.len().saturating_sub(if busy { 0 } else { 1 });
                            Ok(())
                        }
                        AgentCmd::Interrupt => {
                            queue.clear();
                            write_line(&mut stdin, &ctl(json!({"subtype":"interrupt"}))).await
                        }
                        AgentCmd::Permission { id, reply } => {
                            if let Some(p) = pending.remove(&id) {
                                let resp = match reply {
                                    PermReply::Option(o) if o == "allow" => json!({"behavior":"allow","updatedInput":p.input}),
                                    PermReply::Option(o) if o == "always" => json!({"behavior":"allow","updatedInput":p.input,"updatedPermissions":p.suggestions}),
                                    PermReply::DenyWithNote(n) => json!({"behavior":"deny","message":format!("The user denied this. Their note: {n}")}),
                                    _ => json!({"behavior":"deny","message":"The user denied this action."}),
                                };
                                write_line(&mut stdin, &json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":resp}})).await
                            } else { Ok(()) }
                        }
                        AgentCmd::Answer { id, answers } => {
                            if let Some(p) = pending.remove(&id) {
                                let qs = parse_questions(&p.input);
                                let mut map = serde_json::Map::new();
                                for (q, a) in qs.iter().zip(answers.iter()) { map.insert(q.question.clone(), json!(a)); }
                                let mut input = p.input.clone();
                                input["answers"] = Value::Object(map);
                                write_line(&mut stdin, &json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{"behavior":"allow","updatedInput":input}}})).await
                            } else { Ok(()) }
                        }
                        AgentCmd::PlanReply { id, approve, accept_edits, note } => {
                            if let Some(p) = pending.remove(&id) {
                                debug_assert_eq!(p.tool, "ExitPlanMode");
                                let resp = if approve {
                                    json!({"behavior":"allow","updatedInput":p.input})
                                } else {
                                    json!({"behavior":"deny","message":format!("The user wants to keep planning. {}", note.unwrap_or_default())})
                                };
                                let r = write_line(&mut stdin, &json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":resp}})).await;
                                if approve && accept_edits {
                                    store.set("claude.mode", "acceptEdits");
                                    let _ = write_line(&mut stdin, &ctl(json!({"subtype":"set_permission_mode","mode":"acceptEdits"}))).await;
                                    info.write().unwrap().mode = Some("acceptEdits".into());
                                }
                                r
                            } else { Ok(()) }
                        }
                        AgentCmd::SetModel(m) => {
                            store.set("claude.model", &m);
                            info.write().unwrap().model = Some(m.clone());
                            let model = if m == "default" { Value::Null } else { json!(m) };
                            write_line(&mut stdin, &ctl(json!({"subtype":"set_model","model":model}))).await
                        }
                        AgentCmd::SetMode(m) => {
                            store.set("claude.mode", &m);
                            info.write().unwrap().mode = Some(m.clone());
                            write_line(&mut stdin, &ctl(json!({"subtype":"set_permission_mode","mode":m}))).await
                        }
                        AgentCmd::SetEffort(e) => {
                            store.set("claude.effort", &e);
                            restart_requested = true;
                            Err(std::io::Error::other("restart for effort"))
                        }
                        AgentCmd::Restart => { restart_requested = true; Err(std::io::Error::other("restart")) }
                    };
                    if res.is_err() { break; }
                }
            }
        }

        // process ended (or we are restarting it)
        let _ = child.start_kill();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        let tail = err_tail.lock().unwrap().clone();
        info.write().unwrap().state = "down".into();
        for (rid, _) in pending.drain() {
            let _ = ev.send(AgentEvent::Cancelled { id: rid });
        }
        if busy {
            let _ = ev.send(AgentEvent::TurnEnd { stop: "exited".into(), result_text: None, footer: None, error: Some("Claude process ended mid-turn".into()) });
        }
        if !started && tail.contains("already in use") {
            // the id exists from an earlier run that never answered init: resume it
            store.set("claude.started", "1");
        } else if started && (tail.contains("No conversation found") || tail.contains("not found")) && !got_output {
            tracing::warn!("claude: resume found no conversation; starting it with --session-id");
            store.set("claude.started", "0");
        }
        if looks_like_auth(&tail) {
            let _ = ev.send(AgentEvent::AuthRequired(short(&tail, 500)));
        }
        if restart_requested {
            info.write().unwrap().restarts += 1;
            backoff = 3;
            continue;
        }
        let msg = format!("Claude exited ({:?}) after {:.0} s. {}", status.ok().and_then(|s| s.ok()).and_then(|s| s.code()), t0.elapsed().as_secs_f64(), short(tail.lines().last().unwrap_or(""), 300));
        tracing::warn!("{msg}");
        let _ = ev.send(AgentEvent::Exited(msg));
        if t0.elapsed() > Duration::from_secs(120) {
            backoff = 3;
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(120);
        info.write().unwrap().restarts += 1;
    }
}
