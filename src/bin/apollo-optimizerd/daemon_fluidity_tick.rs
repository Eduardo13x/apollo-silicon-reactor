use apollo_engine::engine::fluidity::FluidityGpu;
use apollo_engine::engine::fluidity::{FluiditySignal, FluidityState, StutterEvidence};
use apollo_engine::engine::ioreport::GpuActiveResidency;
use apollo_engine::engine::process_classifier::ProcessSnapshot;
use std::time::{Duration, Instant};

pub struct FluidityTickInput<'a> {
    pub proc_snaps: &'a [ProcessSnapshot],
    /// VM and scheduler evidence the compositor-CPU reading cannot see.
    pub stutter: StutterEvidence,
    pub gpu: FluidityGpu,
    pub cycle_dt_secs: f32,

    pub fluidity_state: &'a mut FluidityState,
}

pub struct FluidityTickOutput {
    pub fl_signal: FluiditySignal,
}

pub(crate) fn fluidity_gpu(
    residency: Option<GpuActiveResidency>,
    watts: Option<(f32, Instant)>,
    hardware_cores: u32,
    now: Instant,
) -> FluidityGpu {
    if let Some(fraction) = residency.and_then(|s| s.fraction()) {
        return FluidityGpu::Residency(fraction as f32);
    }
    match watts {
        Some((w, at))
            if w.is_finite()
                && w >= 0.0
                && now
                    .checked_duration_since(at)
                    .is_some_and(|age| age <= Duration::from_secs(12)) =>
        {
            FluidityGpu::PowerEstimate(
                (w / super::daemon_thermal_tick::gpu_power_reference_watts(hardware_cores))
                    .clamp(0.0, 1.0),
            )
        }
        _ => FluidityGpu::Unknown,
    }
}

pub fn run_fluidity_tick(input: FluidityTickInput) -> FluidityTickOutput {
    input.fluidity_state.update(
        input
            .proc_snaps
            .iter()
            .map(|p| (p.pid, p.name.as_str(), p.cpu_percent)),
        input.gpu,
        input.cycle_dt_secs,
        input.stutter,
    );

    FluidityTickOutput {
        fl_signal: FluiditySignal::from(&*input.fluidity_state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fluidity_tick_updates_state_from_proc_snaps() {
        let mut state = apollo_engine::engine::fluidity::FluidityState::new();
        let procs: Vec<(u32, String, f32)> = vec![
            (415, "WindowServer".to_string(), 25.0),
            (1234, "Brave".to_string(), 5.0),
        ];

        let proc_snaps = procs
            .into_iter()
            .map(|(pid, name, cpu_percent)| ProcessSnapshot {
                pid,
                name,
                cpu_percent,
                rss_bytes: 0,
                is_zombie: false,
                secs_since_foreground: 0,
                secs_since_user_interaction: 0,
                has_network: false,
                has_gui_window: false,
                wakeups_per_sec: 0.0,
                parent_alive: true,
                process_uptime_secs: 0,
                faults_total: 0,
                pageins_total: 0,
                is_translated: false,
                mach_port_count: 0,
                cpu_contention: None,
                is_app_bundle: false,
            })
            .collect::<Vec<_>>();

        let input = FluidityTickInput {
            proc_snaps: &proc_snaps,
            gpu: FluidityGpu::Unknown,
            cycle_dt_secs: 0.5,

            stutter: StutterEvidence::default(),
            fluidity_state: &mut state,
        };

        for _ in 0..10 {
            run_fluidity_tick(FluidityTickInput {
                proc_snaps: &proc_snaps,
                gpu: FluidityGpu::Unknown,
                cycle_dt_secs: 0.5,

                stutter: StutterEvidence::default(),
                fluidity_state: input.fluidity_state,
            });
        }
        assert!(input.fluidity_state.windowserver_cpu_ema > 20.0);
    }

    #[test]
    fn fluidity_signal_snapshot_is_clone_independent() {
        let mut state = apollo_engine::engine::fluidity::FluidityState::new();
        let _sig = apollo_engine::engine::fluidity::FluiditySignal::from(&state);
        // Mutating state after snapshot must not affect snapshot
        state.update(
            vec![(415, "WindowServer", 50.0)],
            0.0,
            0.5,
            StutterEvidence::default(),
        );
    }

    #[test]
    fn gpu_precedence_age_and_missing_are_explicit() {
        use apollo_engine::engine::ioreport::GpuResidencySource;
        let now = Instant::now();
        let watts = Some((8.0, now));
        let mut zero =
            GpuActiveResidency::from_sample(0.0, GpuResidencySource::IoReport, Duration::ZERO)
                .unwrap();
        assert_eq!(
            fluidity_gpu(Some(zero), watts, 8, now),
            FluidityGpu::Residency(0.0)
        );
        zero.age_ms = 3001;
        assert_eq!(
            fluidity_gpu(Some(zero), watts, 8, now),
            FluidityGpu::PowerEstimate(0.5)
        );
        assert_eq!(
            fluidity_gpu(None, watts, 10, now),
            FluidityGpu::PowerEstimate(0.4)
        );
        assert_eq!(
            fluidity_gpu(None, watts, 8, now + Duration::from_secs(13)),
            FluidityGpu::Unknown
        );
        for invalid in [None, Some((-1.0, now)), Some((f32::NAN, now))] {
            assert_eq!(fluidity_gpu(None, invalid, 8, now), FluidityGpu::Unknown);
        }
    }
}
