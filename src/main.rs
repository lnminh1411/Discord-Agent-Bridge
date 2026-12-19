//! Discord Agent Bridge: Claude Code and Antigravity CLIs relayed to Discord,
//! one channel each, owner only. `agent-bridge run` in a console,
//! `agent-bridge service` under the Windows service manager.

mod agent;
mod bot;
mod config;
mod service;
mod store;
mod sys;

use std::path::PathBuf;
use std::sync::Arc;

fn init_log(state_dir: &std::path::Path, console: bool) -> tracing_appender::non_blocking::WorkerGuard {
    use tracing_subscriber::prelude::*;
    let dir = state_dir.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let file = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("bridge")
        .filename_suffix("log")
        .max_log_files(14)
        .build(&dir)
        .expect("log dir");
    let (nb, guard) = tracing_appender::non_blocking(file);
    let filter = || tracing_subscriber::EnvFilter::try_from_env("BRIDGE_LOG").unwrap_or_else(|_| "agent_bridge=info,serenity=warn".into());
    let reg = tracing_subscriber::registry().with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(nb).with_filter(filter()));
    if console {
        reg.with(tracing_subscriber::fmt::layer().with_filter(filter())).init();
    } else {
        reg.init();
    }
    guard
}

pub fn config_path(args: &[String]) -> PathBuf {
    args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from).unwrap_or_else(config::default_config_path)
}

pub async fn run_until(cfg: Arc<config::Config>, shutdown: tokio::sync::watch::Receiver<bool>) -> anyhow::Result<()> {
    if !sys::single_instance() {
        anyhow::bail!("another agent-bridge is already running (service or console)");
    }
    sys::kill_children_with_this_process();
    tracing::info!("=== agent-bridge {} pid {} config {}", env!("CARGO_PKG_VERSION"), std::process::id(), cfg.source);
    bot::run(cfg, shutdown).await
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("service") => service::start(),
        Some("check") => {
            let cfg = config::Config::load(&config_path(&args))?;
            println!("config: {}", cfg.source);
            println!("owner {} guild {:?} claude ch {:?} agy ch {:?}", cfg.owner, cfg.guild, cfg.ch_claude, cfg.ch_agy);
            println!("claude {} ({})", cfg.claude_exe.display(), cfg.claude_exe.exists());
            println!("agy {} ({})", cfg.agy_exe.display(), cfg.agy_exe.exists());
            println!("workdir {} add {:?} state {}", cfg.workdir.display(), cfg.add_dirs, cfg.state_dir.display());
            Ok(())
        }
        _ => {
            let cfg = Arc::new(config::Config::load(&config_path(&args))?);
            let _g = init_log(&cfg.state_dir, true);
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                let (tx, rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    let _ = tx.send(true);
                });
                run_until(cfg, rx).await
            })
        }
    }
}
