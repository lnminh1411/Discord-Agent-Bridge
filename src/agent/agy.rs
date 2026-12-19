//! Antigravity CLI driver over ACP (`agy acp`, JSON-RPC 2.0 on stdio). The
//! conversation id is fixed: `session/new` once, then `session/resume` (falls
//! back to `session/load`, whose history replay is not shown).

use super::*;
use crate::config::Config;
use crate::store::Store;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};

#[derive(Debug)]
enum Pending {
    Init,
    Resume,
    Load,
    New,
    Prompt,
    Other(&'static str),
}

struct PermReq {
    rpc_id: Value,
    options: Vec<PermOption>,
}

pub fn spawn(cfg: Arc<Config>, store: Arc<Store>, env: Arc<HashMap<String, String>>) -> AgentHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let info: SharedInfo = Arc::new(RwLock::new(AgentInfo {
        state: "starting".into(),
        efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
        ..Default::default()
    }));
    tokio::spawn(run(cfg, store, env, cmd_rx, ev_tx, info.clone()));
    AgentHandle { cmd: cmd_tx, events: ev_rx, info }
}

async fn send(stdin: &mut ChildStdin, v: &Value) -> std::io::Result<()> {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    stdin.write_all(s.as_bytes()).await?;
    stdin.flush().await
}

fn text_of(content: &Value) -> Option<String> {
    match content {
        Value::Object(_) => content.get("text").and_then(Value::as_str).map(str::to_string),
        Value::Array(a) => Some(a.iter().filter_map(text_of).collect::<Vec<_>>().join("")),
        _ => None,
    }
}

fn apply_session_result(r: &Value, info: &SharedInfo) {
    let mut i = info.write().unwrap();
    if let Some(cfgs) = r.get("configOptions").and_then(Value::as_array) {
        for c in cfgs {
            let opts: Vec<(String, String)> = c
                .get("options")
                .and_then(Value::as_array)
                .map(|o| {
                    o.iter()
                        .filter_map(|x| Some((x.get("value")?.as_str()?.to_string(), x.get("name").and_then(Value::as_str).unwrap_or("").to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let cur = c.get("currentValue").and_then(Value::as_str).map(str::to_string);
            match c.get("id").and_then(Value::as_str) {
                Some("model") => {
                    i.models = opts;
                    i.model = cur;
                }
                Some("mode") => {
                    i.modes = opts;
                    i.mode = cur;
                }
                Some("thought_level") => {
                    if !opts.is_empty() {
                        i.efforts = opts.into_iter().map(|(v, _)| v).collect();
                    }
                    i.effort = cur;
                }
                _ => {}
            }
        }
    }
    if i.modes.is_empty() {
        if let Some(ms) = r["modes"]["availableModes"].as_array() {
            i.modes = ms
                .iter()
                .filter_map(|m| Some((m.get("id")?.as_str()?.to_string(), m.get("name").and_then(Value::as_str).unwrap_or("").to_string())))
                .collect();
            i.mode = r["modes"]["currentModeId"].as_str().map(str::to_string);
        }
    }
}

fn perm_kind(k: &str) -> PermKind {
    match k {
        "allow_always" => PermKind::AllowAlways,
        "allow_once" => PermKind::Allow,
        _ => PermKind::Deny,
    }
}

fn tool_detail(u: &Value) -> Option<String> {
    let args = u.get("rawInput").or_else(|| u.get("args"))?;
    for k in ["CommandLine", "command", "Command", "Path", "path", "Url", "url", "Query", "query", "Pattern", "pattern"] {
        if let Some(s) = args.get(k).and_then(Value::as_str) {
            return Some(short(&s.replace('\n', " "), 160));
        }
    }
    None
}

fn perm_detail(tc: &Value) -> String {
    if let Some(items) = tc.get("content").and_then(Value::as_array) {
        for it in items {
            if it.get("type").and_then(Value::as_str) == Some("diff") {
                let path = it.get("path").and_then(Value::as_str).unwrap_or("");
                let old = it.get("oldText").and_then(Value::as_str).unwrap_or("");
                let new = it.get("newText").and_then(Value::as_str).unwrap_or("");
                let mut d = String::new();
                for l in short(old, 1200).lines() {
                    d.push_str(&format!("- {l}\n"));
                }
                for l in short(new, 1800).lines() {
                    d.push_str(&format!("+ {l}\n"));
                }
                return format!("`{path}`\n```diff\n{d}```");
            }
        }
    }
    let raw = tc.get("rawInput").or_else(|| tc.get("args")).cloned().unwrap_or(Value::Null);
    if let Some(cmd) = raw.get("CommandLine").or_else(|| raw.get("command")).and_then(Value::as_str) {
        return format!("```\n{}\n```", short(cmd, 3000));
    }
    format!("```json\n{}\n```", short(&serde_json::to_string_pretty(&raw).unwrap_or_default(), 3000))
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
    let mut queue: VecDeque<AgentCmd> = VecDeque::new();
    loop {
        info.write().unwrap().state = "starting".into();
        let mut cmd = Command::new(&cfg.agy_exe);
        cmd.arg("acp")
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
                let _ = ev.send(AgentEvent::Exited(format!("could not start {}: {e}", cfg.agy_exe.display())));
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
                    tracing::debug!("agy stderr: {l}");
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
        let mut next_id: u64 = 1;
        let mut pending: HashMap<u64, Pending> = HashMap::new();
        let mut perms: HashMap<String, PermReq> = HashMap::new();
        let mut sid: Option<String> = None;
        let mut ready = false;
        let mut busy = false;
        let mut replaying = false;
        let mut restart_requested = false;
        let mut turn_text = false;
        let mut pending_question: Option<String> = None;
        // agy sends no compaction event: watch the context size instead
        let mut last_used: u64 = 0;
        let mut compact_from: Option<u64> = None;
        let add_dirs: Vec<Value> = cfg.add_dirs.iter().map(|d| json!(d)).collect();
        let cwd = cfg.workdir.to_string_lossy().to_string();

        macro_rules! call {
            ($method:expr, $params:expr, $kind:expr) => {{
                let id = next_id;
                next_id += 1;
                pending.insert(id, $kind);
                send(&mut stdin, &json!({"jsonrpc":"2.0","id":id,"method":$method,"params":$params})).await
            }};
        }

        if call!("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}), Pending::Init).is_err() {
            continue;
        }

        loop {
            if ready && !busy {
                if let Some(AgentCmd::Prompt { text, images }) = queue.pop_front() {
                    if text.trim_start().starts_with("/compact") {
                        compact_from = Some(last_used);
                    }
                    let mut parts: Vec<Value> = images.iter().map(|im| json!({"type":"image","mimeType":im.mime,"data":im.b64})).collect();
                    parts.push(json!({"type":"text","text":text}));
                    let s = sid.clone().unwrap_or_default();
                    if call!("session/prompt", json!({"sessionId":s,"prompt":parts}), Pending::Prompt).is_err() {
                        break;
                    }
                    busy = true;
                    turn_text = false;
                    pending_question = None;
                    let mut i = info.write().unwrap();
                    i.state = "busy".into();
                    i.queued = queue.len();
                }
            }
            tokio::select! {
                line = out.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
                    let method = m.get("method").and_then(Value::as_str);
                    let has_id = m.get("id").map(|v| !v.is_null()).unwrap_or(false);
                    match (method, has_id) {
                        // a response to one of our calls
                        (None, true) => {
                            let id = m["id"].as_u64().unwrap_or(0);
                            let Some(kind) = pending.remove(&id) else { continue };
                            let err = m.get("error").cloned();
                            let res = m.get("result").cloned().unwrap_or(Value::Null);
                            match kind {
                                Pending::Init => {
                                    if let Some(e) = &err {
                                        tracing::warn!("agy initialize failed: {e}");
                                        break;
                                    }
                                    match store.get("agy.session") {
                                        Some(s) => { let _ = call!("session/resume", json!({"sessionId":s,"cwd":cwd,"mcpServers":[],"additionalDirectories":add_dirs}), Pending::Resume); }
                                        None => { let _ = call!("session/new", json!({"cwd":cwd,"mcpServers":[],"additionalDirectories":add_dirs}), Pending::New); }
                                    }
                                }
                                Pending::Resume | Pending::Load | Pending::New => {
                                    replaying = false;
                                    if let Some(e) = err {
                                        let msg = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                                        tracing::warn!("agy {kind:?} failed: {e}");
                                        if looks_like_auth(&msg) || e.get("code").and_then(Value::as_i64) == Some(-32000) {
                                            info.write().unwrap().state = "signed out".into();
                                            let _ = ev.send(AgentEvent::AuthRequired(msg));
                                            break;
                                        }
                                        let s = store.get("agy.session").unwrap_or_default();
                                        match kind {
                                            Pending::Resume => { replaying = true; let _ = call!("session/load", json!({"sessionId":s,"cwd":cwd,"mcpServers":[],"additionalDirectories":add_dirs}), Pending::Load); }
                                            Pending::Load => {
                                                let _ = ev.send(AgentEvent::Notice { title: "Antigravity conversation lost".into(), body: format!("agy could not resume conversation `{s}` ({}). Starting a new one; its id replaces the old.", short(&msg, 200)), warn: true });
                                                let _ = call!("session/new", json!({"cwd":cwd,"mcpServers":[],"additionalDirectories":add_dirs}), Pending::New);
                                            }
                                            _ => break,
                                        }
                                        continue;
                                    }
                                    let s = res.get("sessionId").and_then(Value::as_str).map(str::to_string).or_else(|| store.get("agy.session"));
                                    if let Some(s) = &s { store.set("agy.session", s); }
                                    sid = s.clone();
                                    apply_session_result(&res, &info);
                                    {
                                        let mut i = info.write().unwrap();
                                        i.session_id = s;
                                        i.state = "idle".into();
                                    }
                                    ready = true;
                                    let want = store.get("agy.model").unwrap_or_else(|| cfg.agy_model.clone());
                                    let cur = info.read().unwrap().model.clone();
                                    if !want.is_empty() && cur.as_deref() != Some(want.as_str()) {
                                        tracing::info!("agy: model {:?} -> {want}", cur);
                                        let s = sid.clone().unwrap_or_default();
                                        let _ = call!("session/set_config_option", json!({"sessionId":s,"configId":"model","value":want}), Pending::Other("set model"));
                                        info.write().unwrap().model = Some(want);
                                    }
                                    let _ = ev.send(AgentEvent::Ready);
                                    tracing::info!("agy: conversation {:?} open ({kind:?})", sid);
                                }
                                Pending::Prompt => {
                                    busy = false;
                                    info.write().unwrap().state = "idle".into();
                                    if let Some(e) = err {
                                        let msg = e.get("message").and_then(Value::as_str).unwrap_or("error").to_string();
                                        let data = e.get("data").map(|d| d.to_string()).unwrap_or_default();
                                        if looks_like_auth(&msg) || looks_like_auth(&data) {
                                            info.write().unwrap().state = "signed out".into();
                                            let _ = ev.send(AgentEvent::AuthRequired(msg.clone()));
                                        }
                                        let _ = ev.send(AgentEvent::TurnEnd { stop: "error".into(), result_text: None, footer: None, error: Some(format!("{msg} {}", short(&data, 300))) });
                                        continue;
                                    }
                                    let stop = res.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn").to_string();
                                    if let Some(pre) = compact_from.take() {
                                        let _ = ev.send(AgentEvent::Compaction { trigger: "manual".into(), pre_tokens: Some(pre).filter(|&n| n > 0), post_tokens: Some(last_used).filter(|&n| n > 0 && n != pre) });
                                    }
                                    let u = &res["usage"];
                                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                                    let k = |x: u64| if x >= 1000 { format!("{:.1}k", x as f64 / 1000.0) } else { x.to_string() };
                                    let (model, ctx) = { let i = info.read().unwrap(); (i.model.clone().unwrap_or_default(), i.context.clone()) };
                                    let mut footer = format!("{model} · {} out · {} thought", k(n("outputTokens")), k(n("thoughtTokens")));
                                    if let Some(c) = ctx { footer = format!("{model} · ctx {c} · {} out · {} thought", k(n("outputTokens")), k(n("thoughtTokens"))); }
                                    let _ = turn_text;
                                    let _ = ev.send(AgentEvent::TurnEnd { stop: stop.clone(), result_text: None, footer: Some(footer), error: if stop == "refusal" { Some("refused".into()) } else { None } });
                                    if let Some(q) = pending_question.take() {
                                        tracing::debug!("agy turn ended on question {q}");
                                    }
                                }
                                Pending::Other(what) => {
                                    if let Some(e) = err {
                                        let _ = ev.send(AgentEvent::Status(format!("{what} failed: {}", short(&e.to_string(), 200))));
                                    }
                                }
                            }
                        }
                        // a request from the agent
                        (Some(meth), true) => {
                            let rpc_id = m["id"].clone();
                            let p = &m["params"];
                            if meth == "session/request_permission" {
                                let tc = &p["toolCall"];
                                let key = format!("p{}", match &rpc_id { Value::String(s) => s.clone(), v => v.to_string() });
                                let options: Vec<PermOption> = p["options"].as_array().map(|o| o.iter().map(|x| PermOption {
                                    id: x.get("optionId").and_then(Value::as_str).unwrap_or("").to_string(),
                                    label: x.get("name").and_then(Value::as_str).unwrap_or("?").to_string(),
                                    kind: perm_kind(x.get("kind").and_then(Value::as_str).unwrap_or("")),
                                }).collect()).unwrap_or_default();
                                let name = tc.get("name").and_then(Value::as_str).unwrap_or("tool");
                                let title = tc.get("title").and_then(Value::as_str).map(|t| format!("{name}: {}", short(t, 200))).unwrap_or_else(|| name.to_string());
                                let _ = ev.send(AgentEvent::Permission { id: key.clone(), title, detail: perm_detail(tc), options: options.clone() });
                                perms.insert(key, PermReq { rpc_id, options });
                            } else {
                                tracing::debug!("agy request {meth} unsupported");
                                let _ = send(&mut stdin, &json!({"jsonrpc":"2.0","id":rpc_id,"error":{"code":-32601,"message":"not supported by the bridge"}})).await;
                            }
                        }
                        // a notification
                        (Some("session/update"), false) => {
                            let u = &m["params"]["update"];
                            let kind = u.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
                            match kind {
                                "available_commands_update" => {
                                    if let Some(c) = u.get("availableCommands").and_then(Value::as_array) {
                                        info.write().unwrap().commands = c.iter().filter_map(|x| Some((x.get("name")?.as_str()?.to_string(), x.get("description").and_then(Value::as_str).unwrap_or("").to_string()))).collect();
                                    }
                                }
                                "usage_update" => {
                                    let used = u.get("used").and_then(Value::as_u64).unwrap_or(0);
                                    let size = u.get("size").and_then(Value::as_u64).unwrap_or(0);
                                    if size > 0 { info.write().unwrap().context = Some(format!("{:.0}k/{:.0}k", used as f64 / 1000.0, size as f64 / 1000.0)); }
                                    // auto-compaction: a big drop outside a /compact turn
                                    if compact_from.is_none() && last_used > 40_000 && used > 0 && used * 10 < last_used * 6 {
                                        let _ = ev.send(AgentEvent::Compaction { trigger: "auto".into(), pre_tokens: Some(last_used), post_tokens: Some(used) });
                                    }
                                    if used > 0 { last_used = used; }
                                }
                                "session_info_update" => {
                                    if let Some(t) = u.get("title").and_then(Value::as_str) { info.write().unwrap().title = Some(t.to_string()); }
                                }
                                "current_mode_update" => {
                                    if let Some(mo) = u.get("currentModeId").or_else(|| u.get("modeId")).and_then(Value::as_str) { info.write().unwrap().mode = Some(mo.to_string()); }
                                }
                                "config_option_update" | "config_options_update" => {
                                    apply_session_result(u, &info);
                                }
                                _ if replaying => {}
                                "agent_thought_chunk" => if let Some(t) = text_of(&u["content"]) { let _ = ev.send(AgentEvent::Thinking(t)); },
                                "agent_message_chunk" => if let Some(t) = text_of(&u["content"]) { turn_text = true; let _ = ev.send(AgentEvent::Text(t)); },
                                "user_message_chunk" => {}
                                "tool_call" => {
                                    let id = u.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
                                    let name = u.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                                    if name == "ask_question" {
                                        let qs = u["rawInput"]["questions"].as_array().or_else(|| u["args"]["questions"].as_array()).cloned().unwrap_or_default();
                                        let questions: Vec<Question> = qs.iter().map(|q| Question {
                                            header: None,
                                            question: q.get("question").and_then(Value::as_str).unwrap_or("?").to_string(),
                                            options: q.get("options").and_then(Value::as_array).map(|o| o.iter().map(|x| match x {
                                                Value::String(s) => (s.clone(), None),
                                                _ => (x.get("label").and_then(Value::as_str).unwrap_or("?").to_string(), x.get("description").and_then(Value::as_str).map(str::to_string)),
                                            }).collect()).unwrap_or_default(),
                                            multi: q.get("is_multi_select").and_then(Value::as_bool).unwrap_or(false),
                                        }).collect();
                                        pending_question = Some(id.clone());
                                        let _ = ev.send(AgentEvent::Question { id: format!("q{id}"), questions });
                                        continue;
                                    }
                                    let title = u.get("title").and_then(Value::as_str).unwrap_or(&name).to_string();
                                    let _ = ev.send(AgentEvent::Tool { id, title: format!("{name}"), detail: tool_detail(u).or(Some(short(&title, 160))) });
                                }
                                "tool_call_update" => {
                                    let id = u.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
                                    match u.get("status").and_then(Value::as_str) {
                                        Some("completed") => { let _ = ev.send(AgentEvent::ToolDone { id, ok: true }); }
                                        Some("failed") => { let _ = ev.send(AgentEvent::ToolDone { id, ok: false }); }
                                        _ => {}
                                    }
                                }
                                "plan" => {
                                    if let Some(es) = u.get("entries").and_then(Value::as_array) {
                                        let plan = es.iter().map(|e| {
                                            let mark = match e.get("status").and_then(Value::as_str) { Some("completed") => "☑", Some("in_progress") => "▶", _ => "☐" };
                                            format!("{mark} {}", e.get("content").and_then(Value::as_str).unwrap_or(""))
                                        }).collect::<Vec<_>>().join("\n");
                                        let _ = ev.send(AgentEvent::Plan(plan));
                                    }
                                }
                                other => {
                                    let s = u.to_string();
                                    if s.to_lowercase().contains("compact") {
                                        let _ = ev.send(AgentEvent::Compaction { trigger: other.to_string(), pre_tokens: None, post_tokens: None });
                                    } else {
                                        tracing::debug!("agy update {other}: {}", short(&s, 300));
                                    }
                                }
                            }
                        }
                        (Some(other), false) => tracing::debug!("agy notification {other}"),
                        (None, false) => {}
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return };
                    let s = sid.clone().unwrap_or_default();
                    let r = match cmd {
                        p @ AgentCmd::Prompt { .. } => { queue.push_back(p); info.write().unwrap().queued = queue.len(); Ok(()) }
                        AgentCmd::Interrupt => {
                            queue.clear();
                            for (_, p) in perms.drain() {
                                let _ = send(&mut stdin, &json!({"jsonrpc":"2.0","id":p.rpc_id,"result":{"outcome":{"outcome":"cancelled"}}})).await;
                            }
                            send(&mut stdin, &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":s}})).await
                        }
                        AgentCmd::Permission { id, reply } => {
                            if let Some(p) = perms.remove(&id) {
                                let opt = match reply {
                                    PermReply::Option(o) => o,
                                    PermReply::DenyWithNote(_) => p.options.iter().find(|o| o.kind == PermKind::Deny).map(|o| o.id.clone()).unwrap_or_else(|| "deny".into()),
                                };
                                send(&mut stdin, &json!({"jsonrpc":"2.0","id":p.rpc_id,"result":{"outcome":{"outcome":"selected","optionId":opt}}})).await
                            } else { Ok(()) }
                        }
                        AgentCmd::Answer { answers, .. } => {
                            // ask_question ends the turn; the answer is the next prompt
                            queue.push_front(AgentCmd::Prompt { text: answers.join("\n"), images: vec![] });
                            Ok(())
                        }
                        AgentCmd::PlanReply { .. } => Ok(()),
                        AgentCmd::SetModel(mo) => {
                            store.set("agy.model", &mo);
                            info.write().unwrap().model = Some(mo.clone());
                            call!("session/set_config_option", json!({"sessionId":s,"configId":"model","value":mo}), Pending::Other("set model"))
                        }
                        AgentCmd::SetMode(mo) => call!("session/set_mode", json!({"sessionId":s,"modeId":mo}), Pending::Other("set mode")),
                        AgentCmd::SetEffort(e) => call!("session/set_config_option", json!({"sessionId":s,"configId":"thought_level","value":e}), Pending::Other("set thinking level")),
                        AgentCmd::Restart => { restart_requested = true; Err(std::io::Error::other("restart")) }
                    };
                    if r.is_err() { break; }
                }
            }
        }

        let _ = child.start_kill();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        let tail = err_tail.lock().unwrap().clone();
        info.write().unwrap().state = "down".into();
        for (id, _) in perms.drain() {
            let _ = ev.send(AgentEvent::Cancelled { id });
        }
        if busy {
            let _ = ev.send(AgentEvent::TurnEnd { stop: "exited".into(), result_text: None, footer: None, error: Some("agy process ended mid-turn".into()) });
        }
        if looks_like_auth(&tail) {
            let _ = ev.send(AgentEvent::AuthRequired(short(&tail, 500)));
        }
        if restart_requested {
            info.write().unwrap().restarts += 1;
            backoff = 3;
            continue;
        }
        let msg = format!("agy exited ({:?}) after {:.0} s. {}", status.ok().and_then(|s| s.ok()).and_then(|s| s.code()), t0.elapsed().as_secs_f64(), short(tail.lines().last().unwrap_or(""), 300));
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
