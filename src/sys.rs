//! Windows plumbing: a kill-on-close job object so every CLI child (and its
//! own children: shells, MCP servers) dies with the bridge, and the user's
//! environment (HKCU\Environment) merged in, which a service does not get.

use std::collections::HashMap;

pub fn kill_children_with_this_process() {
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            tracing::warn!("CreateJobObject failed");
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            tracing::warn!("job object setup failed (already in a job without breakaway?)");
        }
        // the handle is leaked on purpose: closing it (process exit) kills the children
    }
}

fn expand(v: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find('%') {
            let name = &after[..j];
            match env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
                Some((_, val)) => out.push_str(val),
                None => {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
            }
            rest = &after[j + 1..];
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Process env + the user's registry env (PATH appended, others override).
pub fn user_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let Ok(key) = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).open_subkey("Environment") else { return env };
    let pairs: Vec<(String, String)> = key
        .enum_values()
        .flatten()
        .filter_map(|(name, _)| key.get_value::<String, _>(&name).ok().map(|v| (name, v)))
        .collect();
    for (name, raw) in pairs {
        let val = expand(&raw, &env);
        if name.eq_ignore_ascii_case("PATH") {
            let cur_key = env.keys().find(|k| k.eq_ignore_ascii_case("PATH")).cloned().unwrap_or_else(|| "PATH".into());
            let cur = env.get(&cur_key).cloned().unwrap_or_default();
            let mut parts: Vec<String> = cur.split(';').filter(|s| !s.is_empty()).map(String::from).collect();
            for p in val.split(';').filter(|s| !s.is_empty()) {
                if !parts.iter().any(|q| q.eq_ignore_ascii_case(p)) {
                    parts.push(p.to_string());
                }
            }
            env.insert(cur_key, parts.join(";"));
        } else {
            env.insert(name, val);
        }
    }
    env
}

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// False when another bridge (console or service) already runs: two would
/// both answer every message.
pub fn single_instance() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Global\\DiscordAgentBridge\0".encode_utf16().collect();
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        // leaked on purpose: held until the process exits
        !h.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}
