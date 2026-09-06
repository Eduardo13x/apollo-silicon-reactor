//! Compatibility observer for the retired automatic page-reclaim policy.
//!
//! Global cache purge used to be triggered here from pressure, idle and a
//! post-wake bypass. Those signals are insufficient to justify a disruptive
//! system-wide reclaim. The public controller remains so status and older
//! callers keep compiling, but it cannot mutate the host. Corroborated OOM
//! relief now belongs exclusively to `ContinuityGuardian`.

/// Inert compatibility controller.
pub struct PageReclaim {
    last_freed_bytes: u64,
    pub total_purges: u64,
    pub total_bytes_freed: u64,
    pub disabled_skips_total: u64,
}

impl PageReclaim {
    pub fn new(_is_root: bool) -> Self {
        Self {
            last_freed_bytes: 0,
            total_purges: 0,
            total_bytes_freed: 0,
            disabled_skips_total: 0,
        }
    }

    pub const fn automatic_policy_enabled() -> bool {
        false
    }

    pub fn tick(&mut self, memory_pressure: f64, display_off: bool, foreground_idle: bool) -> u64 {
        self.tick_with_post_wake(memory_pressure, display_off, foreground_idle, false)
    }

    /// The post-wake argument is retained only for source compatibility. It
    /// never weakens the continuity policy and never produces a host mutation.
    pub fn tick_with_post_wake(
        &mut self,
        _memory_pressure: f64,
        _display_off: bool,
        _foreground_idle: bool,
        _post_wake_reclaim: bool,
    ) -> u64 {
        self.disabled_skips_total = self.disabled_skips_total.saturating_add(1);
        0
    }

    pub const fn last_freed_bytes(&self) -> u64 {
        self.last_freed_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_automatic_path_is_inert() {
        let mut reclaim = PageReclaim::new(true);
        assert_eq!(reclaim.tick(1.0, true, true), 0);
        assert_eq!(reclaim.tick_with_post_wake(1.0, false, false, true), 0);
        assert_eq!(reclaim.total_purges, 0);
        assert_eq!(reclaim.total_bytes_freed, 0);
        assert_eq!(reclaim.disabled_skips_total, 2);
    }

    #[test]
    fn root_capability_cannot_reenable_the_retired_policy() {
        assert!(!PageReclaim::automatic_policy_enabled());
        assert_eq!(PageReclaim::new(true).last_freed_bytes(), 0);
        assert_eq!(PageReclaim::new(false).last_freed_bytes(), 0);
    }
}
