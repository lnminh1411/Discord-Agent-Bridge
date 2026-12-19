//! Deletes messages whose time is up. Deadlines live in SQLite, so a service
//! or PC restart only delays them. A sweep also catches anything a lost
//! timer missed (the board's notices included): every bot message whose embed
//! footer or last line reads `auto-delete <N>s` goes once <N> s have passed.

use super::Shared;
use super::slot::http_status;
use crate::store::now;
use serenity::all::*;
use std::sync::Arc;
use std::time::Duration;

fn ttl_marker(m: &Message) -> Option<i64> {
    let parse = |s: &str| -> Option<i64> {
        let i = s.find("auto-delete ")?;
        let rest = &s[i + "auto-delete ".len()..];
        let n: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if rest[n.len()..].starts_with('s') { n.parse().ok() } else { None }
    };
    for e in &m.embeds {
        if let Some(f) = &e.footer {
            if let Some(n) = parse(&f.text) {
                return Some(n);
            }
        }
    }
    m.content.lines().last().and_then(parse)
}

async fn sweep(shared: &Shared, http: &Http) {
    let Some(me) = shared.bot_user.get().copied() else { return };
    let chans: Vec<u64> = shared.slots.read().unwrap().keys().copied().collect();
    for c in chans {
        let ch = ChannelId::new(c);
        let msgs = match ch.messages(http, GetMessages::new().limit(100)).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("sweep {ch}: {e}");
                continue;
            }
        };
        for m in msgs {
            if m.author.id != me {
                continue;
            }
            let Some(ttl) = ttl_marker(&m) else { continue };
            let due = m.timestamp.unix_timestamp() + ttl;
            if !shared.store.is_scheduled(c, m.id.get()) {
                shared.store.schedule_delete(c, m.id.get(), due);
            }
        }
    }
}

pub async fn run(shared: Arc<Shared>, http: Arc<Http>) {
    tokio::time::sleep(Duration::from_secs(5)).await;
    sweep(&shared, &http).await;
    let mut last_sweep = std::time::Instant::now();
    loop {
        for (c, m) in shared.store.due_deletions(now()) {
            match ChannelId::new(c).delete_message(&http, MessageId::new(m)).await {
                Ok(()) => shared.store.unschedule(c, m),
                Err(e) => match http_status(&e) {
                    Some((404, _)) | Some((_, 10008)) | Some((_, 10003)) => shared.store.unschedule(c, m),
                    Some((403, _)) => {
                        tracing::warn!("delete {m}: forbidden; dropping");
                        shared.store.unschedule(c, m);
                    }
                    _ => {
                        tracing::warn!("delete {m}: {e}; retry in 60 s");
                        shared.store.schedule_delete(c, m, now() + 60);
                    }
                },
            }
        }
        if last_sweep.elapsed() > Duration::from_secs(600) {
            last_sweep = std::time::Instant::now();
            sweep(&shared, &http).await;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}
