//! Configuration: `config.toml` (optional) plus the Discord keys read from the
//! ESP32 board's `settings.h`, so the token lives in one place.

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileCfg {
    settings_h: Option<String>,
    token: Option<String>,
    app_id: Option<String>,
    owner_id: Option<String>,
    guild_id: Option<String>,
    ch_claude: Option<String>,
    ch_agy: Option<String>,
    claude_exe: Option<String>,
    agy_exe: Option<String>,
    workdir: Option<String>,
    add_dirs: Option<Vec<String>>,
    state_dir: Option<String>,
    thinking_ttl_s: Option<u64>,
    notice_ttl_s: Option<u64>,
    create_channels: Option<bool>,
    agy_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub token: String,
    pub owner: u64,
    pub guild: Option<u64>,
    pub ch_claude: Option<u64>,
    pub ch_agy: Option<u64>,
    pub claude_exe: PathBuf,
    pub agy_exe: PathBuf,
    pub workdir: PathBuf,
    pub add_dirs: Vec<String>,
    pub state_dir: PathBuf,
    /// Thinking / tool-progress messages are deleted this long after their last change.
    pub thinking_ttl: u64,
    /// "Not logged in" and similar notices.
    pub notice_ttl: u64,
    /// Create #claude / #antigravity in the guild when no channel id is configured.
    pub create_channels: bool,
    /// agy model when the conversation opens, unless /model picked another
    pub agy_model: String,
    pub source: String,
}

/// `#define KEY "value"` lines of a C header.
pub fn parse_defines(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let l = line.trim();
        let Some(rest) = l.strip_prefix("#define") else { continue };
        let rest = rest.trim_start();
        let Some((key, val)) = rest.split_once(char::is_whitespace) else { continue };
        let val = val.trim();
        if let Some(v) = val.strip_prefix('"') {
            if let Some(end) = v.find('"') {
                out.insert(key.to_string(), v[..end].to_string());
            }
        }
    }
    out
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Users\Default"))
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

/// The repo root: the exe lives in `<repo>\bin\` (installed) or `K:\cache\cargo-target\...` (dev).
pub fn default_config_path() -> PathBuf {
    let beside = exe_dir().join("config.toml");
    if beside.exists() {
        return beside;
    }
    let up = exe_dir().join("..").join("config.toml");
    if up.exists() {
        return up;
    }
    PathBuf::from(r"E:\Discord Agent Bridge\config.toml")
}

fn id(v: Option<&String>) -> Option<u64> {
    v.and_then(|s| s.trim().parse::<u64>().ok()).filter(|&n| n != 0)
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let file: FileCfg = if path.exists() {
            let t = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            toml::from_str(&t).with_context(|| format!("parse {}", path.display()))?
        } else {
            FileCfg::default()
        };
        let settings_h = file
            .settings_h
            .clone()
            .unwrap_or_else(|| r"E:\ESP32 PC Controller\firmware\main\settings.h".into());
        let defs = std::fs::read_to_string(&settings_h).map(|t| parse_defines(&t)).unwrap_or_default();
        let pick = |own: &Option<String>, key: &str| -> Option<String> {
            own.clone().filter(|s| !s.is_empty()).or_else(|| defs.get(key).cloned().filter(|s| !s.is_empty()))
        };
        let token = pick(&file.token, "DISCORD_TOKEN").ok_or_else(|| anyhow!("no Discord token (config.toml token or DISCORD_TOKEN in {settings_h})"))?;
        let owner = id(pick(&file.owner_id, "DISCORD_OWNER_ID").as_ref()).ok_or_else(|| anyhow!("no owner id (DISCORD_OWNER_ID)"))?;
        let _ = pick(&file.app_id, "DISCORD_APP_ID");
        let state_dir = file.state_dir.clone().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"E:\Discord Agent Bridge\state"));
        Ok(Config {
            token,
            owner,
            guild: id(pick(&file.guild_id, "DISCORD_GUILD_ID").as_ref()),
            ch_claude: id(pick(&file.ch_claude, "DISCORD_CH_CLAUDE").as_ref()),
            ch_agy: id(pick(&file.ch_agy, "DISCORD_CH_AGY").as_ref()),
            claude_exe: file.claude_exe.clone().map(PathBuf::from).unwrap_or_else(|| home().join(r".local\bin\claude.exe")),
            agy_exe: file.agy_exe.clone().map(PathBuf::from).unwrap_or_else(|| home().join(r"AppData\Local\agy\bin\agy.exe")),
            workdir: file.workdir.clone().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"K:\")),
            add_dirs: file.add_dirs.clone().unwrap_or_else(|| vec![r"C:\".into(), r"E:\".into(), r"J:\".into()]),
            state_dir,
            thinking_ttl: file.thinking_ttl_s.unwrap_or(600),
            notice_ttl: file.notice_ttl_s.unwrap_or(300),
            create_channels: file.create_channels.unwrap_or(true),
            agy_model: file.agy_model.clone().unwrap_or_else(|| "gemini-helium".into()),
            source: format!("{} + {}", path.display(), settings_h),
        })
    }
}

