//! Demand-driven native sampling. Only the worker owns the IOKit reader.

use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant};

use apollo_engine::engine::ioreport::{IOReportReader, IOReportSnapshot};

const MIN_INTERVAL: Duration = Duration::from_millis(900);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(3);

enum ResultKind {
    Unavailable,
    Read(Option<IOReportSnapshot>),
}

struct SampleResult {
    epoch: u64,
    observed_at: Instant,
    kind: ResultKind,
}

pub struct IOReportSampler {
    request: SyncSender<u64>,
    result: Receiver<SampleResult>,
    epoch: u64,
    outstanding: bool,
    disabled: bool,
    sleeping: bool,
    last_request: Option<Instant>,
    latest: Option<(Instant, IOReportSnapshot)>,
}

impl IOReportSampler {
    pub fn spawn() -> Option<Self> {
        let mut reader = None;
        Self::spawn_with(move |reset| {
            let reader = reader.get_or_insert_with(|| {
                let reader = IOReportReader::new();
                if reader.available {
                    tracing::info!("IOReport subscription active (worker)");
                } else {
                    tracing::info!("IOReport unavailable; keeping existing sensor fallbacks");
                }
                reader
            });
            if !reader.available {
                ResultKind::Unavailable
            } else if reset {
                reader.begin_sample();
                ResultKind::Read(None)
            } else {
                ResultKind::Read(reader.end_sample())
            }
        })
    }

    fn spawn_with(mut read: impl FnMut(bool) -> ResultKind + Send + 'static) -> Option<Self> {
        let (request, requests) = mpsc::sync_channel(1);
        let (replies, result) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("apollo-ioreport".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                {
                    extern "C" {
                        fn pthread_set_qos_class_self_np(
                            class: libc::c_uint,
                            priority: libc::c_int,
                        ) -> libc::c_int;
                    }
                    // QOS_CLASS_UTILITY (sys/qos.h).
                    unsafe { pthread_set_qos_class_self_np(0x11, 0) };
                }
                let mut previous_epoch = None;
                while let Ok(epoch) = requests.recv() {
                    let observed_at = Instant::now();
                    let kind = read(previous_epoch != Some(epoch));
                    previous_epoch = Some(epoch);
                    let unavailable = matches!(kind, ResultKind::Unavailable);
                    if replies
                        .try_send(SampleResult {
                            epoch,
                            observed_at,
                            kind,
                        })
                        .is_err()
                        || unavailable
                    {
                        break;
                    }
                }
            })
            .map_err(|error| tracing::warn!(%error, "IOReport worker not started"))
            .ok()?;
        Some(Self::new(request, result))
    }

    fn new(request: SyncSender<u64>, result: Receiver<SampleResult>) -> Self {
        Self {
            request,
            result,
            epoch: 0,
            outstanding: false,
            disabled: false,
            sleeping: false,
            last_request: None,
            latest: None,
        }
    }

    pub fn poll(
        &mut self,
        now: Instant,
        wake: bool,
        sleeping: bool,
    ) -> Option<&(Instant, IOReportSnapshot)> {
        if wake || (sleeping && !self.sleeping) {
            self.epoch = self.epoch.wrapping_add(1);
            self.last_request = None;
            self.latest = None;
        }
        self.sleeping = sleeping;
        if self.disabled {
            return None;
        }
        match self.result.try_recv() {
            Ok(result) => {
                self.outstanding = false;
                match result.kind {
                    ResultKind::Unavailable => {
                        self.disabled = true;
                        self.latest = None;
                    }
                    ResultKind::Read(sample) if result.epoch == self.epoch => {
                        self.last_request = Some(result.observed_at);
                        self.latest = sample.map(|sample| (result.observed_at, sample));
                    }
                    ResultKind::Read(_) => {}
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.disabled = true;
                self.latest = None;
            }
            Err(TryRecvError::Empty) => {}
        }
        if sleeping || self.disabled {
            return None;
        }
        self.latest
            .as_ref()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= MAX_SAMPLE_AGE)
    }

    /// Dispatch from the ordinary sensor phase, after pause/dry-run gates.
    pub fn request_sample(&mut self, now: Instant) {
        if self.sleeping || self.disabled {
            return;
        }
        if !self.outstanding
            && self
                .last_request
                .is_none_or(|last| now.saturating_duration_since(last) >= MIN_INTERVAL)
        {
            match self.request.try_send(self.epoch) {
                Ok(()) => {
                    self.outstanding = true;
                    self.last_request = Some(now);
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.disabled = true;
                    self.latest = None;
                }
                Err(TrySendError::Full(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel_fixture() -> (IOReportSampler, Receiver<u64>, SyncSender<SampleResult>) {
        let (request, requested) = mpsc::sync_channel(1);
        let (reply, result) = mpsc::sync_channel(1);
        (IOReportSampler::new(request, result), requested, reply)
    }

    #[test]
    fn one_in_flight_and_prewake_results_do_not_cross_resume() {
        let (mut sampler, requested, reply) = channel_fixture();
        let start = Instant::now();
        assert!(sampler.poll(start, false, false).is_none());
        sampler.request_sample(start);
        let old = requested.try_recv().unwrap();
        assert!(sampler.poll(start + MIN_INTERVAL, false, false).is_none());
        sampler.request_sample(start + MIN_INTERVAL);
        assert!(
            requested.try_recv().is_err(),
            "no queue growth on a stalled probe"
        );
        assert!(sampler.poll(start + MIN_INTERVAL, false, true).is_none());
        sampler.request_sample(start + MIN_INTERVAL);
        assert!(sampler.poll(start + MIN_INTERVAL, true, false).is_none());
        reply
            .try_send(SampleResult {
                epoch: old,
                observed_at: start,
                kind: ResultKind::Read(Some(IOReportSnapshot::default())),
            })
            .unwrap();
        assert!(sampler.poll(start + MIN_INTERVAL, false, false).is_none());
        sampler.request_sample(start + MIN_INTERVAL);
        assert_ne!(requested.try_recv().unwrap(), old);
    }

    #[test]
    fn late_samples_expire_and_transport_failure_clears_measurement() {
        let (mut sampler, requested, reply) = channel_fixture();
        let start = Instant::now();
        sampler.poll(start, false, false);
        sampler.request_sample(start);
        let epoch = requested.try_recv().unwrap();
        reply
            .try_send(SampleResult {
                epoch,
                observed_at: start,
                kind: ResultKind::Read(Some(IOReportSnapshot::default())),
            })
            .unwrap();
        assert!(sampler.poll(start, false, false).is_some());
        sampler.request_sample(start);
        assert!(requested.try_recv().is_err(), "normal cadence is unchanged");
        assert!(sampler
            .poll(
                start + MAX_SAMPLE_AGE + Duration::from_millis(1),
                false,
                false
            )
            .is_none());
        drop(reply);
        assert!(sampler.poll(start, false, false).is_none());
        assert!(sampler.disabled);
    }

    #[test]
    fn sleeping_does_not_start_native_work() {
        let (mut sampler, requested, _) = channel_fixture();
        assert!(sampler.poll(Instant::now(), false, true).is_none());
        sampler.request_sample(Instant::now());
        assert!(requested.try_recv().is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires Apple Silicon IOReport support"]
    fn native_worker_refreshes_residency_in_a_new_wake_epoch() {
        fn read_gpu(sampler: &mut IOReportSampler) -> f64 {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let now = Instant::now();
                if let Some((at, sample)) = sampler.poll(now, false, false) {
                    assert!(sample.p_cluster_cores > 0 && sample.e_cluster_cores > 0);
                    return sample
                        .gpu_residency(at.elapsed())
                        .unwrap()
                        .fraction()
                        .unwrap();
                }
                assert!(
                    now < deadline && !sampler.disabled,
                    "no native sample from worker"
                );
                sampler.request_sample(now);
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let mut sampler = IOReportSampler::spawn().unwrap();
        let before = read_gpu(&mut sampler);
        assert!(sampler.poll(Instant::now(), true, false).is_none());
        let after = read_gpu(&mut sampler);
        println!("IOReport GPU across simulated wake: {before:.3} -> {after:.3}");
    }
}
