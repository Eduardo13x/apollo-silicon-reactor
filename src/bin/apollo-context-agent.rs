//! User-session context publisher.
//!
//! The sampler emits only bounded numeric aggregates. It keeps no raw window,
//! process, audio, or frame data and does not write a state file.

use std::thread;
use std::time::Duration;

#[cfg(target_os = "macos")]
use apollo_engine::engine::context_agent::{
    observe_foreground_macos, send_foreground_activation, ForegroundActivation,
};
use apollo_engine::engine::context_agent::{send_once, send_webflow_once, ContextCollector};
#[cfg(target_os = "macos")]
use apollo_engine::engine::{daemon_helpers::shared_host_monotonic_ns, lock_ext::LockRecover};
#[cfg(target_os = "macos")]
use std::sync::{Condvar, Mutex};

#[cfg(target_os = "macos")]
static FOCUS: (Mutex<Option<ForegroundActivation>>, Condvar) = (Mutex::new(None), Condvar::new());

#[cfg(target_os = "macos")]
extern "C" fn on_foreground(pid: i32) {
    if let Some(activation) = u32::try_from(pid)
        .ok()
        .and_then(ForegroundActivation::capture)
    {
        *FOCUS.0.lock_recover() = Some(activation);
        FOCUS.1.notify_one();
    }
}

#[cfg(target_os = "macos")]
fn run_focus_sender() {
    loop {
        let activation = {
            let mut newest = FOCUS
                .1
                .wait_while(FOCUS.0.lock_recover(), |slot| slot.is_none())
                .unwrap_or_else(|error| error.into_inner());
            newest.take()
        };
        if let Some(event) = activation
            .filter(|event| shared_host_monotonic_ns().is_some_and(|now| event.is_fresh(now)))
        {
            let _ = send_foreground_activation(event);
        }
    }
}
use apollo_engine::engine::webflow_native::ContextWebFlowServer;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

fn main() {
    let _ = thread::Builder::new()
        .name("apollo-webflow-agent".to_string())
        .spawn(run_webflow_ingress);
    #[cfg(target_os = "macos")]
    {
        let sampler = thread::Builder::new()
            .name("apollo-context-sampler".into())
            .spawn(sample_context);
        if sampler.is_ok() {
            let sender = thread::Builder::new()
                .name("apollo-focus-sender".into())
                .spawn(run_focus_sender);
            if sender.is_ok() {
                observe_foreground_macos(on_foreground);
            }
            // Context sampling must survive a missing or disconnected observer.
            if let Ok(sampler) = sampler {
                let _ = sampler.join();
                return;
            }
        }
    }
    sample_context();
}

fn sample_context() {
    let mut collector = ContextCollector::new();
    loop {
        let _ = send_once(&mut collector);
        thread::sleep(SAMPLE_INTERVAL);
    }
}

fn run_webflow_ingress() {
    loop {
        match ContextWebFlowServer::bind_default() {
            Ok(server) => loop {
                if server.serve_once(send_webflow_once).is_err() {
                    thread::sleep(Duration::from_millis(50));
                }
            },
            Err(_) => thread::sleep(Duration::from_secs(1)),
        }
    }
}
