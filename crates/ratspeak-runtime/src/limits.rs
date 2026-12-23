//! What the runtime may hold, set once by the host that builds it.

/// The runtime's share of the host's limits. `Default` is what desktop and
/// Android hosts run with: nothing beyond the user's settings and the
/// protocol's own bounds, and the platform's Activity sizes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeLimits {
    /// The largest LXMF transfer in or out, in bytes, whatever the 1 MB
    /// setting says; `None` leaves it to the setting.
    pub transfer_limit_bytes: Option<usize>,
    /// Reticulum's duplicate-packet hashlist cap; `None` keeps upstream's.
    pub hashlist_maxsize: Option<usize>,
    /// Destinations Reticulum remembers at most; `None` keeps upstream's
    /// linger times alone.
    pub known_destinations_max: Option<usize>,
    pub activity: ActivityLimits,
    /// What the host may run where it runs.
    pub profile: crate::profile::Profile,
}

impl RuntimeLimits {
    /// `chosen` held to the transfer limit.
    pub(crate) fn cap_transfer(&self, chosen: usize) -> usize {
        self.transfer_limit_bytes
            .map_or(chosen, |limit| chosen.min(limit))
    }
}

/// What one Activity capture holds, all of it in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityLimits {
    /// Events the ring keeps, and the bytes they and its preallocated slots
    /// may charge; the oldest go first.
    pub ring_events: usize,
    pub ring_bytes: usize,
    /// Events waiting for the recorder's worker, allocated with the recorder.
    /// The last sixteenth is kept for warnings and errors.
    pub ingress_capacity: usize,
    /// Values a capture gives short pseudonyms; later ones show their full
    /// keyed digest.
    pub tracked_pseudonyms: usize,
}

impl ActivityLimits {
    pub const DESKTOP: Self = Self {
        ring_events: 5_000,
        ring_bytes: 4 * 1024 * 1024,
        ingress_capacity: 1_024,
        tracked_pseudonyms: 4_096,
    };

    pub const MOBILE: Self = Self {
        ring_events: 2_000,
        ring_bytes: 2 * 1024 * 1024,
        ingress_capacity: 1_024,
        tracked_pseudonyms: 2_048,
    };

    /// This build's default.
    pub const PLATFORM: Self = if cfg!(any(target_os = "android", target_os = "ios")) {
        Self::MOBILE
    } else {
        Self::DESKTOP
    };
}

impl Default for ActivityLimits {
    fn default() -> Self {
        Self::PLATFORM
    }
}
