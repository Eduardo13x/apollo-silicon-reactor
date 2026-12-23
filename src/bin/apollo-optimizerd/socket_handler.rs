//! Socket Handler — Unix domain socket server + request dispatch.
//!
//! Extracted from the daemon monolith. Contains:
//! - `run_socket_server()` — bind, listen, spawn per-client threads
//! - `handle_client()` — read request, auth, dispatch
//! - `process_request()` — the 22-arm command dispatcher
//! - `broadcast_current_status()` — push updates to subscribers
//! - `is_peer_root()` — peer credential check

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use anyhow::Context;
use chrono::Utc;

use apollo_engine::engine::capabilities::{
    detect_capabilities, detect_capabilities_with_write_probes,
};
use apollo_engine::engine::context_agent::MAX_CONTEXT_PAYLOAD_BYTES;
use apollo_engine::engine::daemon_helpers::{
    frozen_state_path, kill_switch_path, metrics_path, socket_path, unfreeze_outcome_events,
    unfreeze_pids_verified_outcome, write_frozen_state,
};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::policy_store::{append_jsonl, FeedbackEntry};
use apollo_engine::engine::protocol::{DaemonRequest, DaemonResponse};
use apollo_engine::engine::types::{
    DaemonStatus, FrozenProcessInfo, HardPath, HealthReport, RuntimeMetrics, UsageResponse,
};
use apollo_engine::engine::webflow_types::{accept_process_webflow, MAX_WEBFLOW_MESSAGE_BYTES};

use super::{SharedState, STOP_REQUESTED};

const CONTEXT_AGENT_EXECUTABLE: &str = "/usr/local/libexec/apollo-context-agent";

// ── Peer Authentication ────────────────────────────────────────────────────

pub fn is_peer_root(stream: &UnixStream) -> bool {
    // If we're not running as root, anyone who can connect is allowed (usually protected by dir perms)
    if unsafe { libc::geteuid() } != 0 {
        return true;
    }

    if let Some(euid) = peer_uid(stream) {
        return euid == 0;
    }
    // Default to false for security if we can't verify
    false
}

fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    #[cfg(target_os = "macos")]
    {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        (result == 0).then_some(euid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stream;
        None
    }
}

pub(super) fn active_console_uid() -> Option<libc::uid_t> {
    fs::metadata("/dev/console")
        .ok()
        .map(|metadata| metadata.uid() as libc::uid_t)
        .filter(|uid| *uid != 0)
}

#[cfg(target_os = "macos")]
fn peer_executable_path(stream: &UnixStream) -> Option<PathBuf> {
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    };
    if result != 0 || pid <= 0 {
        return None;
    }
    let mut bytes = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let path_length = unsafe {
        libc::proc_pidpath(
            pid,
            bytes.as_mut_ptr().cast(),
            libc::PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if path_length <= 0 {
        return None;
    }
    bytes.truncate(path_length as usize);
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

#[cfg(not(target_os = "macos"))]
fn peer_executable_path(_stream: &UnixStream) -> Option<PathBuf> {
    None
}

fn trusted_context_agent_binary(path: &Path) -> bool {
    if path != Path::new(CONTEXT_AGENT_EXECUTABLE) {
        return false;
    }
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0
    })
}

fn context_request_allowed(
    peer_uid: Option<libc::uid_t>,
    peer_executable: Option<&Path>,
    trusted_agent_binary: bool,
    daemon_euid: libc::uid_t,
    console_uid: Option<libc::uid_t>,
    request_bytes: usize,
) -> bool {
    agent_request_allowed(
        peer_uid,
        peer_executable,
        trusted_agent_binary,
        daemon_euid,
        console_uid,
        request_bytes,
        MAX_CONTEXT_PAYLOAD_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn agent_request_allowed(
    peer_uid: Option<libc::uid_t>,
    peer_executable: Option<&Path>,
    trusted_agent_binary: bool,
    daemon_euid: libc::uid_t,
    console_uid: Option<libc::uid_t>,
    request_bytes: usize,
    maximum_request_bytes: usize,
) -> bool {
    if request_bytes > maximum_request_bytes {
        return false;
    }
    let Some(peer_uid) = peer_uid else {
        return false;
    };
    if daemon_euid == 0 {
        peer_uid != 0
            && console_uid == Some(peer_uid)
            && peer_executable == Some(Path::new(CONTEXT_AGENT_EXECUTABLE))
            && trusted_agent_binary
    } else {
        peer_uid == daemon_euid
    }
}

// ── Client Handler ─────────────────────────────────────────────────────────

pub fn handle_client(mut stream: UnixStream, state: &SharedState) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let is_root = is_peer_root(&stream);
    let peer_uid = peer_uid(&stream);

    // Lee y parsea la peticion (reader se libera al salir del bloque)
    let req_result = {
        let mut reader = BufReader::new(&stream);
        const MAX_REQUEST_BYTES: u64 = 65_536;
        let mut line = String::new();
        match reader.by_ref().take(MAX_REQUEST_BYTES).read_line(&mut line) {
            Ok(_) => serde_json::from_str::<DaemonRequest>(&line)
                .map(|request| (request, line.len()))
                .map_err(|e| format!("invalid request: {e}")),
            Err(e) => Err(format!("read error: {e}")),
        }
    };

    let (mut req, request_bytes) = match req_result {
        Ok(request) => request,
        Err(msg) => {
            if let Ok(text) = serde_json::to_string(&DaemonResponse::Error { message: msg }) {
                let _ = writeln!(stream, "{text}");
            }
            return;
        }
    };
    req.sanitize();

    if let DaemonRequest::SubmitContext { summary } = &req {
        let peer_executable = peer_executable_path(&stream);
        let trusted_agent_binary = peer_executable
            .as_deref()
            .is_some_and(trusted_context_agent_binary);
        let allowed = context_request_allowed(
            peer_uid,
            peer_executable.as_deref(),
            trusted_agent_binary,
            unsafe { libc::geteuid() },
            active_console_uid(),
            request_bytes,
        );
        let response = if !allowed {
            DaemonResponse::Error {
                message: "context submission requires the active console user".to_string(),
            }
        } else {
            match state.submit_context(*summary) {
                Ok(()) => DaemonResponse::Ok,
                Err(error) => DaemonResponse::Error {
                    message: format!("context rejected: {error}"),
                },
            }
        };
        if let Ok(text) = serde_json::to_string(&response) {
            let _ = writeln!(stream, "{text}");
        }
        return;
    }

    if let DaemonRequest::SubmitForegroundActivation { activation } = &req {
        let path = peer_executable_path(&stream);
        let console = active_console_uid();
        let allowed = peer_uid.is_some()
            && peer_uid == console
            && context_request_allowed(
                peer_uid,
                path.as_deref(),
                path.as_deref().is_some_and(trusted_context_agent_binary),
                unsafe { libc::geteuid() },
                console,
                request_bytes,
            );
        let response = if allowed
            && super::native_focus::offer(state, peer_uid.unwrap_or_default(), *activation)
        {
            DaemonResponse::Ok
        } else {
            DaemonResponse::Error {
                message: "foreground activation rejected".to_string(),
            }
        };
        if let Ok(text) = serde_json::to_string(&response) {
            let _ = writeln!(stream, "{text}");
        }
        return;
    }

    if let DaemonRequest::SubmitWebFlow { event } = &req {
        let peer_executable = peer_executable_path(&stream);
        let trusted_agent_binary = peer_executable
            .as_deref()
            .is_some_and(trusted_context_agent_binary);
        let allowed = agent_request_allowed(
            peer_uid,
            peer_executable.as_deref(),
            trusted_agent_binary,
            unsafe { libc::geteuid() },
            active_console_uid(),
            request_bytes,
            MAX_WEBFLOW_MESSAGE_BYTES + 1_024,
        );
        let response = if !allowed {
            DaemonResponse::Error {
                message: "WebFlow submission requires the active console agent".to_string(),
            }
        } else if accept_process_webflow(event.clone()).is_accepted() {
            if let Some(uid) = peer_uid {
                super::native_focus::notify_navigation(state, uid, event);
            }
            DaemonResponse::Ok
        } else {
            DaemonResponse::Error {
                message: "WebFlow event rejected or ingress full".to_string(),
            }
        };
        if let Ok(text) = serde_json::to_string(&response) {
            let _ = writeln!(stream, "{text}");
        }
        return;
    }

    // Suscripcion push: conexion persistente, el daemon enviara StatusPush cada ciclo
    if let DaemonRequest::Subscribe = req {
        if let Ok(text) = serde_json::to_string(&DaemonResponse::Ok) {
            let _ = writeln!(stream, "{text}");
        }
        if let Ok(write_clone) = stream.try_clone() {
            state.subscribers.lock_recover().push(write_clone);
        }
        // Bloquear hasta que el cliente desconecte; la limpieza es lazy (fallo de escritura)
        let _ = stream.set_read_timeout(None);
        let mut buf = [0u8; 1];
        loop {
            match Read::read(&mut stream, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        return;
    }

    if req.is_privileged() && !is_root {
        if let Ok(text) = serde_json::to_string(&DaemonResponse::Error {
            message: "privileged command requires root/sudo".to_string(),
        }) {
            let _ = writeln!(stream, "{text}");
        }
        return;
    }

    let response = process_request(req, state);
    if let Ok(text) = serde_json::to_string(&response) {
        let _ = writeln!(stream, "{text}");
    }
}

// ── Broadcast ──────────────────────────────────────────────────────────────

/// Broadcast del estado actual a todos los suscriptores.
/// Los streams que fallen (cliente desconectado) se eliminan automaticamente.
pub fn broadcast_current_status(state: &SharedState) {
    if state.subscribers.lock_recover().is_empty() {
        return;
    }
    let DaemonResponse::Status(status) = process_request(DaemonRequest::GetStatus, state) else {
        return;
    };
    let Ok(text) = serde_json::to_string(&DaemonResponse::StatusPush(status)) else {
        return;
    };
    // Single writer. Readers can still register while a socket is backpressured.
    let mut sending = std::mem::take(&mut *state.subscribers.lock_recover());
    sending.retain_mut(|stream| {
        if writeln!(stream, "{text}").is_ok() {
            return true;
        }
        // A partial JSON line cannot be followed by a new frame.
        let _ = stream.shutdown(std::net::Shutdown::Both);
        false
    });
    state.subscribers.lock_recover().append(&mut sending);
}

// ── Request Dispatcher ─────────────────────────────────────────────────────

fn restore_frozen_processes(
    state: &SharedState,
    action_key: &str,
    source: &str,
) -> Result<u64, String> {
    let mut frozen_state = state.frozen_state.lock_recover();
    let outcome = unfreeze_pids_verified_outcome(&frozen_state);
    for pid in outcome.forgettable_pids() {
        frozen_state.remove(&pid);
    }
    write_frozen_state(Path::new(frozen_state_path()), &frozen_state);
    let applied = outcome.applied_count();
    let failed = outcome.failed_pids.clone();
    drop(frozen_state);

    {
        let mut metrics = state.metrics.lock_recover();
        let cycle = metrics.metrics.cycles;
        let receipt_events = unfreeze_outcome_events(action_key, source, cycle, &outcome);
        metrics.metrics.unfreezes_applied += applied;
        metrics
            .metrics
            .actuation
            .record_external_events(cycle, &receipt_events);
    }
    if failed.is_empty() {
        Ok(applied)
    } else {
        Err(format!("SIGCONT failed for PIDs: {failed:?}"))
    }
}

pub fn process_request(req: DaemonRequest, state: &SharedState) -> DaemonResponse {
    match req {
        DaemonRequest::GetStatus => {
            let now = Utc::now();
            let profile = state.policy.lock_recover().profile;
            let latency_target = state.policy.lock_recover().latency_target;
            // Non-blocking metrics: try_lock avoids stalling when the main loop
            // holds the metrics lock during its end-of-cycle update (~100 lines).
            // Fall back to default metrics if busy — dashboard shows stale data
            // briefly, but never hangs.
            let metrics = match state.metrics.try_lock() {
                Ok(m) => m.metrics.clone(),
                Err(_) => {
                    // Lock held by main loop — read last-written snapshot from disk.
                    // This is always ≤1 cycle old (written at end of each cycle).
                    match std::fs::read_to_string(metrics_path()) {
                        Ok(json) => serde_json::from_str(&json).unwrap_or_default(),
                        Err(_) => RuntimeMetrics::default(),
                    }
                }
            };
            let blockers = state.process.lock_recover().last_blockers.clone();
            let thermal_state = state.metrics.lock_recover().thermal_state.clone();
            let throttle_level = state.metrics.lock_recover().throttle_level.clone();
            // Snapshot governor + wake_state, then drop locks before I/O.
            let (
                auto_profile_enabled,
                base_profile,
                override_active,
                override_expires_at,
                override_origin,
                transition_reason,
            ) = {
                let pg = state.policy.lock_recover();
                (
                    pg.governor.auto_profile_enabled,
                    pg.governor.base_profile,
                    pg.governor.manual_override.is_some(),
                    pg.governor.manual_override.as_ref().map(|o| o.expires_at),
                    pg.governor.manual_override.as_ref().map(|o| o.origin),
                    pg.governor.transition_reason.clone(),
                )
            };
            let (grace_active, grace_remaining, last_wake_at, post_wake_policy) = {
                let proc = state.process.lock_recover();
                let ws = &proc.wake_state;
                let ga = ws.post_wake_grace_until.map(|t| t > now).unwrap_or(false);
                let gr = ws
                    .post_wake_grace_until
                    .and_then(|t| (t - now).to_std().ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                (ga, gr, ws.last_wake_at, ws.post_wake_policy.clone())
            };
            let (reactor_mode, reactor_health) = {
                let m = state.metrics.lock_recover();
                (
                    m.reactor_status.mode.clone(),
                    m.reactor_status.health.clone(),
                )
            };
            let frozen_processes: Vec<FrozenProcessInfo> = {
                let fs = state.frozen_state.lock_recover();
                fs.iter()
                    .map(|(&pid, entry)| FrozenProcessInfo {
                        pid,
                        name: entry
                            .process_name
                            .clone()
                            .unwrap_or_else(|| pid.to_string()),
                        frozen_seconds: now
                            .signed_duration_since(entry.frozen_at)
                            .num_seconds()
                            .max(0) as u64,
                        source: entry.source,
                        pressure_at_freeze: entry.pressure_at_freeze,
                    })
                    .collect()
            };
            let status = DaemonStatus {
                running: !state.stop.load(Ordering::Acquire),
                profile,
                latency_target,
                effective_profile: metrics.effective_profile,
                kill_switch: Path::new(kill_switch_path()).exists(),
                throttle_level,
                thermal_state,
                last_blockers: blockers,
                auto_profile_enabled,
                base_profile,
                override_active,
                override_expires_at,
                override_origin,
                transition_reason,
                post_wake_grace_active: grace_active,
                post_wake_grace_remaining_secs: grace_remaining,
                last_wake_at,
                post_wake_policy,
                reactor_mode,
                reactor_health,
                metrics,
                frozen_processes,
            };
            DaemonResponse::Status(status)
        }
        DaemonRequest::GetMetrics => {
            DaemonResponse::Metrics(state.metrics.lock_recover().metrics.clone())
        }
        DaemonRequest::GetUnderstanding { query } => {
            match apollo_engine::engine::machine_understanding::query_published(query) {
                Some(reply) => DaemonResponse::Understanding(reply),
                None => DaemonResponse::Error {
                    message: "machine-understanding-unavailable".to_string(),
                },
            }
        }
        DaemonRequest::GetTopBlockers => {
            DaemonResponse::TopBlockers(state.process.lock_recover().last_blockers.clone())
        }
        DaemonRequest::GetProfileTimeline => DaemonResponse::ProfileTimeline(
            state
                .policy
                .lock_recover()
                .timeline
                .iter()
                .cloned()
                .collect(),
        ),
        DaemonRequest::GetCapabilities => DaemonResponse::Capabilities(detect_capabilities()),
        DaemonRequest::SetProfile {
            profile,
            ttl_minutes,
        } => {
            let ttl = ttl_minutes.unwrap_or(20).clamp(1, 1440);
            state.policy.lock_recover().governor.set_manual_override(
                profile,
                ttl,
                "cli-set-profile".to_string(),
            );
            DaemonResponse::Ok
        }
        DaemonRequest::SetLatencyTarget { target } => {
            state.policy.lock_recover().latency_target = target;
            DaemonResponse::Ok
        }
        DaemonRequest::SetAutoProfile { enabled } => {
            state
                .policy
                .lock_recover()
                .governor
                .set_auto_profile(enabled);
            DaemonResponse::Ok
        }
        DaemonRequest::ClearProfileOverride => {
            state.policy.lock_recover().governor.clear_manual_override();
            DaemonResponse::Ok
        }
        DaemonRequest::Restore => {
            // F3 — A-B-A defense: verify PID identity (name + start_sec) before
            // SIGCONT. If a frozen PID died and was recycled before this CLI-
            // triggered restore arrived, the new occupant must NOT receive our
            // SIGCONT. `unfreeze_pids_verified` re-reads each current PID's
            // kernel start-time and skips mismatches (or gone PIDs) silently.
            // [Gray & Reuter 1992 §11] crash recovery identity invariants.
            // NOTE: kill switch (/var/run/apollo.disable) is intentionally NOT
            // cleared here. Restore reverts Apollo's mutations (frozen PIDs,
            // sysctls) but does not override a manual operator pause.
            // PanicRestore is the correct path to toggle the kill switch.
            match restore_frozen_processes(state, "unfreeze:cli_restore", "cli-restore") {
                Ok(_) => DaemonResponse::Ok,
                Err(message) => DaemonResponse::Error { message },
            }
        }
        DaemonRequest::PanicRestore => {
            // Symlink protection: open with O_NOFOLLOW so the check and create
            // are atomic — no TOCTOU window for a symlink to be swapped in.
            let ks = kill_switch_path();
            let result = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_NOFOLLOW)
                .open(ks);
            if let Err(e) = result {
                return DaemonResponse::Error {
                    message: format!("kill switch create failed (symlink?): {e}"),
                };
            }
            state.policy.lock_recover().governor.set_auto_profile(false);
            // F3 — A-B-A defense (PanicRestore path): same identity check as
            // Restore. PanicRestore is usually invoked during emergencies where
            // the system may have been under severe pressure — higher odds of
            // frozen PIDs having died + been recycled. `unfreeze_pids_verified`
            // skips any PID whose (name, start_sec) no longer matches.
            // [Gray & Reuter 1992 §11] crash recovery identity invariants.
            match restore_frozen_processes(state, "unfreeze:panic_restore", "panic-restore") {
                Ok(_) => DaemonResponse::Ok,
                Err(message) => DaemonResponse::Error { message },
            }
        }
        DaemonRequest::Doctor => {
            let caps = detect_capabilities_with_write_probes();
            // Doctor runs live write probes for memorystatus_control and
            // task_for_pid to confirm the kernel API write paths actually work.
            // Read-only checks (sysctl, swap, VM stats) remain passive.
            let (
                reactor_mode,
                reactor_health,
                reactor_pulses,
                iokit_snapshots,
                iokit_errors,
                qos_foreground,
                qos_background,
                qos_requests,
                qos_noops,
                qos_blocked,
                qos_errors,
                lease_task_qos,
                lease_nice_fallbacks,
                lease_capability_skips,
                kpc_available,
                kpc_ipc,
                kpc_memory_bound,
                memorystatus_runtime_failed,
            ) = {
                let m = state.metrics.lock_recover();
                (
                    m.reactor_status.mode.clone(),
                    m.reactor_status.health.clone(),
                    m.metrics.reactor_pulses,
                    m.metrics.iokit_snapshots,
                    m.metrics.iokit_errors,
                    m.metrics.qos_foreground_count,
                    m.metrics.qos_background_count,
                    m.metrics.qos_requests_count,
                    m.metrics.qos_noop_count,
                    m.metrics.qos_blocked_count,
                    m.metrics.qos_errors,
                    m.metrics.acceleration_lease_task_qos_applied_total,
                    m.metrics.acceleration_lease_nice_fallbacks_total,
                    m.metrics.acceleration_lease_capability_skips_total,
                    m.metrics.kpc_available,
                    m.metrics.kpc_ipc,
                    m.metrics.kpc_memory_bound_score,
                    m.metrics.top_skipped_processes.iter().any(|s| {
                        s.starts_with("memorystatus-send-failed:")
                            || s.starts_with("memorystatus-send-unsupported:")
                    }),
                )
            };
            let checks = vec![
                format!("is_root: {}", caps.is_root),
                format!("taskpolicy: {}", caps.can_taskpolicy),
                format!("sysctl: {}", caps.can_sysctl),
                format!(
                    "kernel_pressure_level_readable: {}",
                    apollo_engine::engine::sysctl_direct::read_i32(
                        "kern.memorystatus_vm_pressure_level"
                    )
                    .is_some()
                ),
                format!(
                    "memorystatus_control_write: {}",
                    caps.memorystatus_probe
                        .as_deref()
                        .unwrap_or("skipped (not root)")
                ),
                format!(
                    "memorystatus_pressure_send_runtime: {}",
                    if !caps.can_memory_pressure_send {
                        "unsupported by this kernel (disabled safely)"
                    } else if memorystatus_runtime_failed {
                        "degraded (runtime failures observed)"
                    } else {
                        "no failures observed"
                    }
                ),
                format!(
                    "task_for_pid: {}",
                    caps.task_for_pid_probe.as_deref().unwrap_or("unknown")
                ),
                format!("mdutil: {}", caps.can_mdutil),
                format!("tmutil: {}", caps.can_tmutil),
                format!("socket_exists: {}", Path::new(socket_path()).exists()),
                format!("kill_switch: {}", Path::new(kill_switch_path()).exists()),
                format!("reactor_mode: {}", reactor_mode),
                format!("reactor_health: {}", reactor_health),
                format!("reactor_pulses: {}", reactor_pulses),
                format!(
                    "swapusage_readable: {}",
                    apollo_engine::engine::sysctl_direct::read_swap_usage().is_some()
                ),
                format!(
                    "memory_pressure_readable: {}",
                    apollo_engine::engine::host_vm_info::read_vm_stats().is_some()
                ),
                format!(
                    "iokit_observed: snapshots={} errors={}",
                    iokit_snapshots, iokit_errors
                ),
                format!(
                    "qos_effective: requests={} foreground={} background={} no_op={} blocked={} errors={}",
                    qos_requests,
                    qos_foreground,
                    qos_background,
                    qos_noops,
                    qos_blocked,
                    qos_errors
                ),
                format!(
                    "interaction_acceleration: task_qos={} nice_fallback={} capability_skips={}",
                    lease_task_qos, lease_nice_fallbacks, lease_capability_skips
                ),
                format!(
                    "kpc_observed: available={} ipc={:.3} memory_bound_proxy={:.3}",
                    kpc_available, kpc_ipc, kpc_memory_bound
                ),
            ];
            DaemonResponse::Doctor { checks }
        }
        DaemonRequest::UsageTop { limit } => {
            let limit = limit.unwrap_or(10).clamp(3, 30);
            let model = state.usage.lock_recover();
            let report = model.usage_model.top_report(limit);
            DaemonResponse::Usage(UsageResponse::Top(report))
        }
        DaemonRequest::UsageExplain { name } => {
            let model = state.usage.lock_recover();
            match model.usage_model.entry_summary(&name) {
                Some(s) => DaemonResponse::Usage(UsageResponse::Explain(s)),
                None => DaemonResponse::Error {
                    message: "usage entry not found".to_string(),
                },
            }
        }
        DaemonRequest::GetLearnedPolicy => {
            let policy = state.policy.lock_recover().learned_policy.clone();
            DaemonResponse::LearnedPolicy(policy)
        }
        DaemonRequest::Feedback { rating, note } => {
            if rating.len() > 256 {
                return DaemonResponse::Error {
                    message: "rating too long (max 256)".to_string(),
                };
            }
            if let Some(ref n) = note {
                if n.len() > 2048 {
                    return DaemonResponse::Error {
                        message: "note too long (max 2048)".to_string(),
                    };
                }
            }
            let entry = FeedbackEntry {
                at: Utc::now(),
                rating,
                note,
            };
            let feedback_path = state.policy.lock_recover().feedback_path.clone();
            append_jsonl(&feedback_path, &entry);
            DaemonResponse::Ok
        }
        DaemonRequest::SetBoostTrialEnabled { enabled } => {
            // Persist first: a failed write must not silently start a new
            // experiment that the operator cannot reliably stop across boots.
            if let Err(error) = apollo_engine::engine::canary_intent::store_boost_enabled(
                std::path::Path::new(apollo_engine::engine::daemon_helpers::canary_intent_path()),
                enabled,
            ) {
                return DaemonResponse::Error {
                    message: format!("boost trial intent not stored: {error}"),
                };
            }
            state
                .micro_canary
                .lock_recover()
                .boost_trial
                .set_enabled(enabled);
            DaemonResponse::Ok
        }
        DaemonRequest::SetCanaryEnabled { enabled } => {
            // Enabling starts B: from the next eligible opportunity the daemon
            // may withhold a real pre-warm. Disabling stops the sampling and
            // lets open experiments drain, so an arm already taken from the
            // machine still reaches its pair.
            let mut canary = state.micro_canary.lock_recover();
            if enabled {
                // Starting B is exactly where the experiment has to say what
                // it tests. Restored when one was already declared, so a
                // switch flipped twice does not start a second experiment
                // under the first one's name.
                match apollo_engine::engine::canary_intent::ensure_experiment(std::path::Path::new(
                    apollo_engine::engine::daemon_helpers::canary_intent_path(),
                )) {
                    Ok(experiment) => canary.declare_intent(experiment),
                    Err(error) => {
                        return DaemonResponse::Error {
                            message: format!(
                                "canary not enabled: an experiment must say what it \
                                 tests and none could be declared ({error})"
                            ),
                        };
                    }
                }
                canary.enable();
            } else {
                canary.disable();
            }
            // Record the instruction now, not on the next persistence cadence:
            // flipping the canary is an explicit act and a restart in between
            // would otherwise silently withdraw it. `off` is recorded as
            // deliberately as `on`, so a stale `on` cannot outrank it later.
            let intent = if enabled {
                apollo_engine::engine::canary_intent::CanaryIntent::On
            } else {
                apollo_engine::engine::canary_intent::CanaryIntent::Off
            };
            let durable = apollo_engine::engine::canary_intent::store_intent(
                std::path::Path::new(apollo_engine::engine::daemon_helpers::canary_intent_path()),
                intent,
            );
            if let Err(error) = &durable {
                tracing::warn!(%error, intent = intent.as_str(), "canary intent not persisted");
            }
            let m = canary.metrics();
            tracing::warn!(
                enabled,
                sampled = m.sampled,
                control_issued = m.control_issued,
                control_honoured = m.control_honoured,
                "micro-canary switch"
            );
            // The switch took effect in memory either way. Reporting plain
            // `Ok` when the file could not be written told the operator the
            // machine would come back this way, and it would not: an operator
            // who turns the canary off and is told it is off should not find
            // it on after a restart.
            match durable {
                Ok(()) => DaemonResponse::Ok,
                Err(error) => DaemonResponse::Error {
                    message: format!(
                        "canary is {} now but the instruction was not saved ({error}); \
                         it will revert on restart",
                        intent.as_str()
                    ),
                },
            }
        }
        DaemonRequest::ArmCanaryBurst { draws } => {
            // Arming does not enable: a burst on a disabled canary sits at zero
            // because `disable` clears it, and the operator has to turn the
            // canary on deliberately either way.
            let cycle = state.metrics.lock_recover().metrics.cycles;
            let granted = state.micro_canary.lock_recover().arm_burst(draws, cycle);
            tracing::warn!(
                requested = draws,
                granted,
                cycle,
                "micro-canary burst armed — the next {granted} eligible \
                 opportunities skip the lottery"
            );
            DaemonResponse::Ok
        }
        DaemonRequest::SetRsiEnabled { enabled } => {
            state
                .rsi_enabled
                .store(enabled, std::sync::atomic::Ordering::Release);
            tracing::warn!(enabled, "rsi learning switch");
            DaemonResponse::Ok
        }
        DaemonRequest::RsiRollback => {
            state
                .rsi_rollback_requested
                .store(true, std::sync::atomic::Ordering::Release);
            tracing::warn!("rsi operator rollback requested");
            DaemonResponse::Ok
        }
        DaemonRequest::Cognitive(request) => match apollo_engine::engine::assistant_api::global() {
            Some(core) => {
                let mut guard = core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                DaemonResponse::Cognitive(guard.handle(request))
            }
            None => DaemonResponse::Error {
                message: "cognitive-core-unavailable".to_string(),
            },
        },
        DaemonRequest::GetSysctlGovernor => {
            let status = state.hardware.lock_recover().sysctl_governor_status.clone();
            DaemonResponse::SysctlGovernor(status)
        }
        DaemonRequest::RevertSysctls => {
            tracing::info!("RevertSysctls requested via RPC — flagging main loop");
            state
                .revert_sysctls_requested
                .store(true, std::sync::atomic::Ordering::Release);
            DaemonResponse::Ok
        }
        DaemonRequest::GetHealth => {
            use apollo_engine::engine::circuit_breaker::CircuitState;
            use apollo_engine::engine::degradation::OperationMode;

            let (cb_state_str, cb_trips) = {
                let pg = state.policy.lock_recover();
                (
                    pg.circuit_breaker.state().as_str().to_string(),
                    pg.circuit_breaker.trips_total,
                )
            };
            let (op_mode_str, failure_rate, deg_transitions) = {
                let pg = state.policy.lock_recover();
                (
                    pg.degradation.mode.as_str().to_string(),
                    pg.degradation.failure_rate_60s(),
                    pg.degradation.transitions_total,
                )
            };
            let (uptime_cycles, total_failures) = {
                let m = state.metrics.lock_recover();
                (m.metrics.cycles, m.metrics.failures)
            };
            let is_emergency = op_mode_str == OperationMode::Emergency.as_str();
            let is_degraded = op_mode_str != OperationMode::Full.as_str();
            let status = if is_emergency {
                "emergency"
            } else if is_degraded || cb_state_str != CircuitState::Closed.as_str() {
                "degraded"
            } else {
                "healthy"
            };
            DaemonResponse::Health(HealthReport {
                status: status.to_string(),
                circuit_breaker: cb_state_str,
                operation_mode: op_mode_str,
                failure_rate_60s: failure_rate,
                uptime_cycles,
                total_failures,
                cb_trips_total: cb_trips,
                degradation_transitions: deg_transitions,
            })
        }
        DaemonRequest::Purge => {
            use crate::main_loop_msg::{MainLoopMsg, MAIN_LOOP_TX};
            let tx = match MAIN_LOOP_TX.get() {
                Some(m) => m.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                None => {
                    return DaemonResponse::PurgeResult {
                        fired: false,
                        reason: "main loop not ready".into(),
                    };
                }
            };
            let (response_tx, response_rx) = std::sync::mpsc::channel();
            if tx.send(MainLoopMsg::CliPurge { response_tx }).is_err() {
                return DaemonResponse::PurgeResult {
                    fired: false,
                    reason: "main loop unreachable".into(),
                };
            }
            response_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap_or(DaemonResponse::PurgeResult {
                    fired: false,
                    reason: "timeout".into(),
                })
        }
        // Subscribe es manejado antes de llegar aqui (en handle_client)
        DaemonRequest::Subscribe => DaemonResponse::Ok,
        DaemonRequest::GetVersion => DaemonResponse::VersionInfo {
            protocol: apollo_engine::engine::protocol::PROTOCOL_VERSION,
            build: env!("CARGO_PKG_VERSION").to_string(),
        },
        DaemonRequest::SubmitContext { .. } | DaemonRequest::SubmitForegroundActivation { .. } => {
            DaemonResponse::Error {
                message: "context requires authenticated socket transport".to_string(),
            }
        }
        DaemonRequest::SubmitWebFlow { .. } => DaemonResponse::Error {
            message: "WebFlow requires authenticated context-agent transport".to_string(),
        },
    }
}

// ── Socket Server ──────────────────────────────────────────────────────────

/// Wrapper that signals bind success/failure via `tx` before entering the accept loop.
/// The main thread waits on `tx` to confirm binding before entering its hot loop,
/// so a bind failure causes an immediate exit(1) rather than a headless second instance.
///
/// Background: if socket bind fails (e.g., another instance is running), the previous
/// code logged an error and returned from the thread — but the daemon continued into its
/// main optimization loop with no socket, no control plane, and in conflict with the
/// other instance over frozen_state.json writes.
pub fn run_socket_server_with_notify(
    state: SharedState,
    tx: std::sync::mpsc::Sender<anyhow::Result<()>>,
) {
    let sp = socket_path();
    let socket_path = Path::new(sp);

    // Probe: can we set up and bind the socket?
    let bind_result = (|| -> anyhow::Result<()> {
        if let Some(parent) = socket_path.parent() {
            HardPath::secure_create_dir_all(parent)?;
        }
        HardPath::verify_no_symlink(socket_path)?;
        if socket_path.exists() {
            fs::remove_file(socket_path)?;
        }
        // A successful bind (and immediate close) confirms we can own the socket.
        // run_socket_server will rebind immediately after — the window is <1ms.
        let probe = UnixListener::bind(socket_path).context("bind socket")?;
        drop(probe);
        fs::remove_file(socket_path).ok();
        Ok(())
    })();

    let _ = tx.send(bind_result);
    // If bind_result was Err, main thread will exit(1) — this thread can return.
    // If bind_result was Ok, run the full server (which re-binds immediately).
    if let Err(e) = run_socket_server(state) {
        tracing::error!(err = ?e, "socket server exited with error");
    }
}

pub fn run_socket_server(state: SharedState) -> anyhow::Result<()> {
    let socket_path = Path::new(socket_path());
    println!("Socket server starting for path: {socket_path:?}");
    if let Some(parent) = socket_path.parent() {
        HardPath::secure_create_dir_all(parent)?;
    }
    HardPath::verify_no_symlink(socket_path)?;
    if socket_path.exists() {
        println!("Stale socket found, removing: {socket_path:?}");
        fs::remove_file(socket_path)?;
    }

    let listener = UnixListener::bind(socket_path).context("bind socket")?;
    println!("Socket server listening on: {socket_path:?}");
    // Socket permissions: 0o660 root:staff — all human users (staff group, GID 20)
    // can connect for read-only queries (status, metrics, subscribe).
    // Mutating commands (SetProfile, Feedback, etc.) require root via getpeereid.
    if unsafe { libc::getuid() } == 0 {
        let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o660));
        if let Ok(c_path) = CString::new(socket_path.as_os_str().as_encoded_bytes()) {
            unsafe {
                const STAFF_GID: libc::gid_t = 20;
                libc::chown(c_path.as_ptr(), 0, STAFF_GID); // root:staff
            }
        }
    } else {
        // Non-root: restrict to owner only.
        let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    }

    // BUG 6 fix: spawn a thread per client so one slow/malicious client doesn't
    // block all others. The old synchronous loop also blocked indefinitely on
    // accept(), preventing clean shutdown when stop=true was set.
    let active_clients = Arc::new(std::sync::atomic::AtomicU32::new(0));
    const MAX_CONCURRENT_CLIENTS: u32 = 32;

    for conn in listener.incoming() {
        if state.stop.load(Ordering::Acquire) || STOP_REQUESTED.load(Ordering::Acquire) {
            break;
        }
        if let Ok(stream) = conn {
            let clients = active_clients.clone();
            // Atomically increment first, then check — prevents race where
            // multiple threads pass the limit check simultaneously.
            let prev = clients.fetch_add(1, Ordering::AcqRel);
            if prev >= MAX_CONCURRENT_CLIENTS {
                clients.fetch_sub(1, Ordering::Relaxed);
                drop(stream);
                continue;
            }
            let state_clone = state.clone();
            thread::spawn(move || {
                handle_client(stream, &state_clone);
                clients.fetch_sub(1, Ordering::Release);
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_submission_requires_the_active_console_uid() {
        let agent = Path::new("/usr/local/libexec/apollo-context-agent");
        assert!(context_request_allowed(
            Some(501),
            Some(agent),
            true,
            0,
            Some(501),
            512
        ));
        assert!(!context_request_allowed(
            Some(501),
            Some(Path::new("/tmp/spoof")),
            true,
            0,
            Some(501),
            512
        ));
        assert!(!context_request_allowed(
            Some(501),
            Some(agent),
            false,
            0,
            Some(501),
            512
        ));
        assert!(!context_request_allowed(
            Some(0),
            Some(agent),
            true,
            0,
            Some(501),
            512
        ));
        assert!(!context_request_allowed(
            Some(502),
            Some(agent),
            true,
            0,
            Some(501),
            512
        ));
        assert!(!context_request_allowed(
            None,
            Some(agent),
            true,
            0,
            Some(501),
            512
        ));
    }

    #[test]
    fn context_submission_is_bounded_and_nonroot_daemon_accepts_only_its_uid() {
        assert!(context_request_allowed(
            Some(501),
            None,
            false,
            501,
            None,
            4_096
        ));
        assert!(!context_request_allowed(
            Some(502),
            None,
            false,
            501,
            None,
            512
        ));
        assert!(!context_request_allowed(
            Some(501),
            None,
            false,
            501,
            None,
            4_097
        ));
    }
}
