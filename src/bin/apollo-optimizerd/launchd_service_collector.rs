//! Cached, read-only launchd inspection from a non-hot utility thread.
//! `launchctl list` observes one bootstrap namespace only; even successful
//! output is PARTIAL coverage, never all system + GUI services.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;

use apollo_engine::engine::machine_understanding::{ProducerPermit, UnderstandingIdentity};

const MAX_LABEL_BYTES: usize = 96;
const MAX_RETURNED_JOBS: usize = 32;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_LINES: usize = 2_048;

type SelectedLaunchdJobs = (Vec<(u32, String)>, u32);

#[derive(Debug, Clone)]
pub struct ServiceJob {
    pub label: String,
    pub pid: u32,
    pub birth_sec: u64,
    pub birth_usec: u64,
    pub observed_ns: u64,
    pub observed_identity: UnderstandingIdentity,
}

#[derive(Debug)]
pub struct ServiceScan {
    pub identity: UnderstandingIdentity,
    pub requested_ns: u64,
    pub sampled_ns: u64,
    pub jobs: Vec<ServiceJob>,
    pub expected_running: u32,
    pub failed: bool,
}

/// In-process-only scoped technical execution evidence. These receipts carry
/// the original opaque owner Arc and never cross IPC/checkpoint/Swift.
#[derive(Debug, Clone)]
pub enum ScanJobEvent {
    Began {
        permit: ProducerPermit,
        identity: UnderstandingIdentity,
        attempt_sequence: u64,
        worker_began_ns: u64,
    },
    Terminal {
        permit: ProducerPermit,
        identity: UnderstandingIdentity,
        attempt_sequence: u64,
        worker_ended_ns: u64,
        failed: bool,
    },
}

/// Unlike a returned service census, a lost event is NOT a worker outcome.
/// All failed bounded sends (including disconnect) must be signaled, so the
/// reader can abstain from any complete prequential cohort claim.
fn send_worker_event<T>(sender: &SyncSender<T>, lost: &AtomicU64, event: T) -> bool {
    if sender.try_send(event).is_ok() {
        true
    } else {
        mark_worker_event_loss(lost);
        false
    }
}

fn mark_worker_event_loss(lost: &AtomicU64) {
    let _ = lost.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
        Some(previous.saturating_add(1))
    });
}

#[derive(Clone)]
struct ScanRequest {
    identity: UnderstandingIdentity,
    now_ns: u64,
    permit: ProducerPermit,
}

pub struct LaunchdServiceCollector {
    request: Option<SyncSender<ScanRequest>>,
    result: Receiver<ServiceScan>,
    worker_events: Receiver<ScanJobEvent>,
    worker_event_losses: Arc<AtomicU64>,
}

impl LaunchdServiceCollector {
    pub fn new() -> Self {
        let (request_tx, request_rx) = mpsc::sync_channel::<ScanRequest>(1);
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let (worker_event_tx, worker_event_rx) = mpsc::sync_channel(2);
        let worker_event_losses = Arc::new(AtomicU64::new(0));
        let worker_losses_for_thread = Arc::clone(&worker_event_losses);
        #[cfg(target_os = "macos")]
        let request = if std::thread::Builder::new()
            .name("apollo-launchd-readonly".into())
            .spawn(move || {
                let mut rotating_offset = 0_usize;
                let mut attempt_sequence = 0_u64;
                while let Ok(request) = request_rx.recv() {
                    attempt_sequence = attempt_sequence.saturating_add(1);
                    let began_ns =
                        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                            .unwrap_or(0);
                    if began_ns > 0 {
                        let _ = send_worker_event(
                            &worker_event_tx,
                            &worker_losses_for_thread,
                            ScanJobEvent::Began {
                                permit: request.permit.clone(),
                                identity: request.identity,
                                attempt_sequence,
                                worker_began_ns: began_ns,
                            },
                        );
                    } else {
                        // An unavailable true Begin clock is also a missing
                        // real job receipt, even though no queue overflowed.
                        mark_worker_event_loss(&worker_losses_for_thread);
                    }
                    let scan = match run_bounded_launchctl_list(rotating_offset, request.identity) {
                        Ok((jobs, expected_running, sampled_ns)) => ServiceScan {
                            identity: request.identity,
                            requested_ns: request.now_ns,
                            sampled_ns,
                            jobs,
                            expected_running,
                            failed: false,
                        },
                        Err(_) => ServiceScan {
                            identity: request.identity,
                            requested_ns: request.now_ns,
                            sampled_ns: 0,
                            jobs: Vec::new(),
                            expected_running: 0,
                            failed: true,
                        },
                    };
                    if !scan.failed && scan.expected_running > 0 {
                        // Never enumerate only the first 32 entries forever.
                        rotating_offset = rotating_offset.saturating_add(MAX_RETURNED_JOBS);
                    }
                    let ended_ns =
                        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                            .unwrap_or(0);
                    if began_ns > 0 && ended_ns > began_ns {
                        let _ = send_worker_event(
                            &worker_event_tx,
                            &worker_losses_for_thread,
                            ScanJobEvent::Terminal {
                                permit: request.permit,
                                identity: request.identity,
                                attempt_sequence,
                                worker_ended_ns: ended_ns,
                                failed: scan.failed,
                            },
                        );
                    } else if began_ns > 0 {
                        // Actual worker ran but END could not be attested.
                        // Keep Begin pending/censored, NEVER synthesize END.
                        mark_worker_event_loss(&worker_losses_for_thread);
                    }
                    let _ = result_tx.try_send(scan);
                }
            })
            .is_ok()
        {
            Some(request_tx)
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let request = {
            drop((request_tx, request_rx, result_tx, worker_event_tx));
            None
        };
        Self {
            request,
            result: result_rx,
            worker_events: worker_event_rx,
            worker_event_losses,
        }
    }

    pub fn supported(&self) -> bool {
        self.request.is_some()
    }

    pub fn request(
        &self,
        identity: UnderstandingIdentity,
        now_ns: u64,
        permit: ProducerPermit,
    ) -> bool {
        self.request.as_ref().is_some_and(|sender| {
            sender
                .try_send(ScanRequest {
                    identity,
                    now_ns,
                    permit,
                })
                .is_ok()
        })
    }

    pub fn poll_event(&self) -> Option<ScanJobEvent> {
        self.worker_events.try_recv().ok()
    }

    /// Only the owner of this non-hot worker drains the transport-quality
    /// counter. It does not contain process names or personal content.
    pub fn take_event_losses(&self) -> u64 {
        self.worker_event_losses.swap(0, Ordering::AcqRel)
    }

    pub fn poll(&self) -> Option<ServiceScan> {
        self.result.try_recv().ok()
    }
}

fn allowed_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Strict parsing. A PID/status/label column from one bootstrap domain is a
/// technical observation, not proof of every service, login or dependency.
fn parse_launchctl_table(text: &str, offset: usize) -> Result<SelectedLaunchdJobs, &'static str> {
    let mut lines = text.lines();
    let header = lines.next().ok_or("missing launchd table header")?;
    if header.split_whitespace().collect::<Vec<_>>() != ["PID", "Status", "Label"] {
        return Err("unrecognized launchctl format");
    }
    let mut active = Vec::new();
    let mut seen_labels = std::collections::BTreeSet::new();
    let mut expected = 0_u32;
    for (index, line) in lines.enumerate() {
        if index >= MAX_LINES {
            return Err("launchctl enumeration too large");
        }
        let columns = line.split_whitespace().collect::<Vec<_>>();
        if columns.len() != 3 {
            return Err("invalid launchctl row");
        }
        if columns[0] == "-" {
            continue;
        }
        let pid = columns[0].parse::<u32>().map_err(|_| "invalid pid")?;
        let _status = columns[1]
            .parse::<i32>()
            .map_err(|_| "invalid job status")?;
        if pid == 0 || !allowed_label(columns[2]) || !seen_labels.insert(columns[2].to_string()) {
            // Unrecognized labels are excluded, not assigned fake identities.
            continue;
        }
        expected = expected.saturating_add(1);
        active.push((pid, columns[2].to_string()));
    }
    let selection = if active.is_empty() {
        Vec::new()
    } else {
        active
            .iter()
            .cycle()
            .skip(offset % active.len())
            .take(MAX_RETURNED_JOBS.min(active.len()))
            .cloned()
            .collect()
    };
    Ok((selection, expected))
}

#[cfg(target_os = "macos")]
fn run_bounded_launchctl_list(
    offset: usize,
    identity: UnderstandingIdentity,
) -> Result<(Vec<ServiceJob>, u32, u64), &'static str> {
    use std::io::{ErrorKind, Read};
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new("/bin/launchctl")
        .arg("list")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "launchctl unavailable")?;
    let mut stdout = child.stdout.take().ok_or("stdout unavailable")?;
    let fd = stdout.as_raw_fd();
    // Non-blocking read and try_wait in the same bounded utility thread.
    // Otherwise a hung child or a full stdout pipe can wedge the collector.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("launchctl pipe cannot be bounded");
    }
    let started = Instant::now();
    let mut bytes = Vec::with_capacity(4096);
    let mut eof = false;
    let finished = loop {
        let mut buffer = [0_u8; 4096];
        match stdout.read(&mut buffer) {
            Ok(0) => eof = true,
            Ok(read) if bytes.len().saturating_add(read) <= MAX_OUTPUT_BYTES => {
                bytes.extend_from_slice(&buffer[..read]);
            }
            Ok(_) => break None,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(_) => break None,
        }
        let status = child.try_wait().map_err(|_| "cannot wait for launchctl")?;
        if eof && status.is_some() {
            break status;
        }
        if started.elapsed() > Duration::from_millis(800) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if finished.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("launchctl timeout or oversized output");
    }
    if !finished.is_some_and(|status| status.success()) {
        return Err("launchctl exited unsuccessfully");
    }
    let table = String::from_utf8(bytes).map_err(|_| "non-UTF8 launchctl data")?;
    let (entries, expected) = parse_launchctl_table(&table, offset)?;
    let sampled_ns = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
        .ok_or("no verified host monotonic clock for launchd scan")?;
    let mut jobs = Vec::with_capacity(entries.len());
    for (pid, label) in entries {
        // Inspect kernel birth in this utility thread as near as possible to
        // launchctl's PID report. The daemon rechecks birth before ingestion.
        if let Some(birth) = apollo_engine::engine::process_identity::ProcessIdentity::from_pid(pid)
        {
            if birth.start_sec > 0 {
                jobs.push(ServiceJob {
                    label,
                    pid,
                    birth_sec: birth.start_sec,
                    birth_usec: birth.start_usec,
                    observed_ns: sampled_ns,
                    observed_identity: identity,
                });
            }
        }
    }
    Ok((jobs, expected, sampled_ns))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r73_bounded_event_transport_reports_every_drop_without_worker_or_host_scan() {
        let (sender, receiver) = mpsc::sync_channel::<u8>(1);
        let lost = AtomicU64::new(0);
        assert!(send_worker_event(&sender, &lost, 1));
        assert!(!send_worker_event(&sender, &lost, 2));
        assert!(!send_worker_event(&sender, &lost, 3));
        assert_eq!(lost.swap(0, Ordering::AcqRel), 2);
        assert_eq!(receiver.try_recv(), Ok(1));
        assert!(send_worker_event(&sender, &lost, 4));
        drop(receiver);
        assert!(!send_worker_event(&sender, &lost, 5));
        assert_eq!(lost.swap(0, Ordering::AcqRel), 1);
        // Numeric overflow must never reset quality back to zero.
        let saturated = AtomicU64::new(u64::MAX);
        assert!(!send_worker_event(&sender, &saturated, 6));
        assert_eq!(saturated.load(Ordering::Relaxed), u64::MAX);
        // Missing real monotonic stamps also indicate an incomplete source
        // stream even without an overfull channel or extra OS probes.
        mark_worker_event_loss(&lost);
        assert_eq!(lost.swap(0, Ordering::AcqRel), 1);
    }

    #[test]
    fn launchd_table_parses_real_shape_without_fabricating_stopped_jobs() {
        let input = "PID\tStatus\tLabel\n-\t0\tcom.apple.disabled\n916\t0\tcom.apple.Finder\n120\t-9\tcom.example.service\n";
        let (jobs, expected) = parse_launchctl_table(input, 0).unwrap();
        assert_eq!(expected, 2);
        assert_eq!(
            jobs,
            [
                (916, "com.apple.Finder".to_string()),
                (120, "com.example.service".to_string())
            ]
        );
    }

    #[test]
    fn launchd_parser_fails_closed_on_truncation_and_unsafe_labels() {
        assert!(parse_launchctl_table("PID Status Name\n12 0 bad", 0).is_err());
        assert!(parse_launchctl_table("PID Status Label\n12 bad com.example", 0).is_err());
        let (jobs, expected) = parse_launchctl_table(
            "PID Status Label\n10 0 /Users/secret\n11 0 com.safe.service\n",
            0,
        )
        .unwrap();
        assert_eq!(expected, 1);
        assert_eq!(jobs[0].1, "com.safe.service");
    }

    #[test]
    fn long_partial_scan_rotates_instead_of_starving_all_but_first_window() {
        let mut table = "PID Status Label\n".to_string();
        for index in 1..=72 {
            table.push_str(&format!(
                "{} 0 com.example.service{}\n",
                1000 + index,
                index
            ));
        }
        let (first, total) = parse_launchctl_table(&table, 0).unwrap();
        let (next, next_total) = parse_launchctl_table(&table, 32).unwrap();
        assert_eq!((total, next_total), (72, 72));
        assert_eq!((first.len(), next.len()), (32, 32));
        assert!(!first.iter().any(|entry| next.contains(entry)));
    }
}
