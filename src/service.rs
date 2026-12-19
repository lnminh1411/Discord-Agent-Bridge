//! Windows service entry ("AgentBridge"). Installed by Install-Service.ps1
//! to run as the user's account, so the CLIs find their sign-ins.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use windows_service::service::*;
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

pub const NAME: &str = "AgentBridge";

define_windows_service!(ffi_main, service_main);

pub fn start() -> anyhow::Result<()> {
    service_dispatcher::start(NAME, ffi_main)?;
    Ok(())
}

fn status(state: ServiceState, code: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running { ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN } else { ServiceControlAccept::empty() },
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: 0,
        wait_hint: Duration::from_secs(20),
        process_id: None,
    }
}

fn service_main(_args: Vec<OsString>) {
    let args: Vec<String> = std::env::args().collect();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let tx = Arc::new(tx);
    let tx2 = tx.clone();
    let Ok(handle) = service_control_handler::register(NAME, move |c| match c {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx2.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let _ = handle.set_service_status(status(ServiceState::Running, 0));
    let code = match crate::config::Config::load(&crate::config_path(&args)) {
        Ok(cfg) => {
            let cfg = Arc::new(cfg);
            let _g = crate::init_log(&cfg.state_dir, false);
            match tokio::runtime::Runtime::new() {
                Ok(rt) => match rt.block_on(crate::run_until(cfg, rx)) {
                    Ok(()) => 0,
                    Err(e) => {
                        tracing::error!("bridge stopped: {e:#}");
                        1
                    }
                },
                Err(_) => 1,
            }
        }
        Err(e) => {
            let _ = std::fs::write(r"E:\Discord Agent Bridge\state\startup-error.txt", format!("{e:#}"));
            1
        }
    };
    let _ = handle.set_service_status(status(ServiceState::Stopped, code));
}
