//! One owned send reference returned by mach_host_self. Not the task self port.
pub(crate) struct HostPort(u32);

impl HostPort {
    pub(crate) fn acquire() -> Self {
        extern "C" {
            fn mach_host_self() -> u32;
        }
        Self(unsafe { mach_host_self() })
    }

    pub(crate) fn raw(&self) -> u32 {
        self.0
    }
}

impl Drop for HostPort {
    fn drop(&mut self) {
        extern "C" {
            fn mach_port_deallocate(task: u32, name: u32) -> i32;
        }
        if self.0 != 0 {
            // Balance just this acquisition, including on early return.
            #[allow(deprecated)]
            unsafe {
                mach_port_deallocate(libc::mach_task_self(), self.0);
            }
        }
    }
}
