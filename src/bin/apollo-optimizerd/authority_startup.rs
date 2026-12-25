//! Bounded wait for the independent Saga authority at daemon start.
//!
//! After reboot, launchd can spawn the daemon before the authority socket
//! exists. A missing or not-yet-listening socket is retried for a fixed
//! budget. Authentication, protocol, and peer failures stay fail-closed and
//! are not retried. The probe never creates an anchor.

use std::time::{Duration, Instant};

use apollo_engine::engine::causal_saga_consumption::AnchorCas;
use apollo_engine::engine::external_anchor_client::{AnchorClientError, ExternalAnchorClient};

/// Covers the same-boot race where the authority binds shortly after the daemon.
pub const AUTHORITY_STARTUP_PROBE_BUDGET: Duration = Duration::from_secs(15);
pub const AUTHORITY_STARTUP_PROBE_INTERVAL: Duration = Duration::from_millis(100);

pub fn probe_until_ready(client: &ExternalAnchorClient) -> Result<(), AnchorClientError> {
    probe_until_ready_within(
        client,
        AUTHORITY_STARTUP_PROBE_BUDGET,
        AUTHORITY_STARTUP_PROBE_INTERVAL,
    )
}

fn probe_until_ready_within(
    client: &ExternalAnchorClient,
    budget: Duration,
    interval: Duration,
) -> Result<(), AnchorClientError> {
    let deadline = Instant::now() + budget;
    loop {
        match client.load(&[0u8; 32]) {
            Ok(_) => return Ok(()),
            Err(error) if probe_error_is_retryable(&error) && Instant::now() < deadline => {
                std::thread::sleep(interval);
            }
            Err(error) => return Err(error),
        }
    }
}

fn probe_error_is_retryable(error: &AnchorClientError) -> bool {
    match error {
        AnchorClientError::Io(io_error) => matches!(
            io_error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::UnexpectedEof
        ),
        AnchorClientError::Ambiguous { .. }
        | AnchorClientError::UntrustedPeer
        | AnchorClientError::Protocol
        | AnchorClientError::Remote
        | AnchorClientError::InvalidAnchor => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::external_anchor_authority::AnchorAuthority;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    fn test_key() -> [u8; 32] {
        [7u8; 32]
    }

    fn client_for(path: PathBuf, key: [u8; 32]) -> ExternalAnchorClient {
        ExternalAnchorClient::new(
            path,
            unsafe { libc::geteuid() },
            key,
            Duration::from_secs(1),
        )
        .expect("client")
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        dir
    }

    fn serve_authority(directory: PathBuf, socket: PathBuf, key: [u8; 32], stop: Arc<AtomicBool>) {
        let mut authority = AnchorAuthority::open(
            directory,
            key,
            unsafe { libc::geteuid() },
            Duration::from_secs(1),
        )
        .expect("open authority");
        let listener = authority.bind(&socket).expect("bind authority");
        while !stop.load(Ordering::SeqCst) {
            // A wake-up connection after the test ends unblocks accept.
            let _ = authority.serve_one(&listener);
        }
    }

    fn stop_authority(path: &std::path::Path, stop: &AtomicBool, server: thread::JoinHandle<()>) {
        stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(path);
        let _ = server.join();
    }

    #[test]
    fn missing_socket_is_retryable_and_protocol_failure_is_not() {
        let missing = AnchorClientError::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(probe_error_is_retryable(&missing));
        assert!(!probe_error_is_retryable(&AnchorClientError::Protocol));
        assert!(!probe_error_is_retryable(&AnchorClientError::UntrustedPeer));
        assert!(!probe_error_is_retryable(&AnchorClientError::InvalidAnchor));
    }

    #[test]
    fn probe_waits_until_authority_socket_appears() {
        let dir = private_dir();
        let path = dir.path().join("authority.sock");
        let client = client_for(path.clone(), test_key());
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let directory = dir.path().to_path_buf();
        let server_path = path.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            serve_authority(directory, server_path, test_key(), server_stop);
        });

        let started = Instant::now();
        probe_until_ready_within(&client, Duration::from_secs(2), Duration::from_millis(50))
            .expect("probe succeeds once the authority answers");
        assert!(started.elapsed() >= Duration::from_millis(200));
        stop_authority(&path, &stop, server);
    }

    #[test]
    fn probe_fails_closed_when_authority_never_appears() {
        let dir = private_dir();
        let client = client_for(dir.path().join("authority.sock"), test_key());
        let started = Instant::now();
        let error = probe_until_ready_within(
            &client,
            Duration::from_millis(250),
            Duration::from_millis(50),
        )
        .expect_err("absent authority stays fail-closed");
        assert!(probe_error_is_retryable(&error));
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn wrong_lineage_is_not_retried_until_the_budget() {
        let dir = private_dir();
        let path = dir.path().join("authority.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let directory = dir.path().to_path_buf();
        let server_path = path.clone();
        let server = thread::spawn(move || {
            serve_authority(directory, server_path, [9u8; 32], server_stop);
        });
        thread::sleep(Duration::from_millis(50));
        let client = client_for(path.clone(), test_key());
        let started = Instant::now();
        let error =
            probe_until_ready_within(&client, Duration::from_secs(2), Duration::from_millis(50))
                .expect_err("wrong lineage stays rejected");
        assert!(matches!(error, AnchorClientError::InvalidAnchor));
        assert!(started.elapsed() < Duration::from_millis(500));
        stop_authority(&path, &stop, server);
    }
}
