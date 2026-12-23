//! Self-only bridge for the disposable Metal experiment. Not part of the daemon.

#[cfg(target_os = "macos")]
mod native {
    use apollo_engine::engine::mach_qos::{
        mach_sys, LatencyTier, MachQoSManager, TaskPolicyLease, ThroughputTier,
    };
    use std::sync::Mutex;

    const DEFAULT: [i32; 2] = [0, 0];
    const TREATMENT: [i32; 2] = [
        mach_sys::LATENCY_QOS_TIER_0,
        mach_sys::THROUGHPUT_QOS_TIER_0,
    ];
    static LEASE: Mutex<Option<TaskPolicyLease>> = Mutex::new(None);

    extern "C" {
        static mach_task_self_: u32;
        fn task_policy_get(
            task: u32,
            flavor: i32,
            policy: *mut i32,
            count: *mut u32,
            get_default: *mut i32,
        ) -> i32;
    }

    fn readback(expected: [i32; 2]) -> bool {
        let mut values = [0; 2];
        let mut count = mach_sys::TASK_QOS_POLICY_COUNT;
        let mut get_default = 0;
        let status = unsafe {
            task_policy_get(
                mach_task_self_,
                mach_sys::TASK_POLICY_QOS,
                values.as_mut_ptr(),
                &mut count,
                &mut get_default,
            )
        };
        if status != mach_sys::KERN_SUCCESS || get_default != 0 || values != expected {
            eprintln!("task_policy_get: kern_return={status} default={get_default} values={values:?} expected={expected:?}");
            return false;
        }
        count == mach_sys::TASK_QOS_POLICY_COUNT
    }

    #[no_mangle]
    pub extern "C" fn apollo_presentation_qos(operation: i32) -> i32 {
        if unsafe { libc::getuid() == 0 || libc::geteuid() == 0 } {
            return 1;
        }
        let Ok(mut active) = LEASE.lock() else {
            return 2;
        };
        match operation {
            0 if active.is_none() && readback(DEFAULT) => 0,
            3 if active.is_some() && readback(TREATMENT) => 0,
            1 if active.is_none() && readback(DEFAULT) => {
                let mut manager = MachQoSManager::new();
                let Some(lease) = manager.acquire_task_policy_lease(std::process::id()) else {
                    return 3;
                };
                let result = manager.set_latency_and_throughput_with_lease(
                    &lease,
                    LatencyTier::Interactive,
                    ThroughputTier::High,
                );
                if !result.success {
                    eprintln!("Apollo task QoS apply: {:?}", result.error);
                    return 4;
                }
                // Keep the original port for undo, even if readback fails.
                *active = Some(lease);
                if readback(TREATMENT) {
                    0
                } else {
                    5
                }
            }
            2 => {
                if let Some(lease) = active.as_ref() {
                    let result = MachQoSManager::new().set_latency_and_throughput_with_lease(
                        lease,
                        LatencyTier::Default,
                        ThroughputTier::Default,
                    );
                    if !result.success {
                        eprintln!("Apollo task QoS restore: {:?}", result.error);
                        return 6;
                    }
                }
                if !readback(DEFAULT) {
                    return 7;
                }
                *active = None;
                0
            }
            _ => 8,
        }
    }
}
