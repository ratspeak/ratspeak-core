//! What a host gives back when the system runs short of memory: replay ring
//! slots (a client reconnecting from an older cursor resyncs instead), idle
//! SQLite page caches, staged attachments, and the allocator's free pages.

use ratspeak_db::DbPool;

use crate::limits::HostLimits;

/// The pressure the system reports, as iOS and Android grade it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
}

impl MemoryPressure {
    /// The iOS library's levels: 0 normal, 1 warning, 2 (or more) critical.
    pub fn from_level(level: i32) -> Self {
        match level {
            ..=0 => Self::Normal,
            1 => Self::Warning,
            _ => Self::Critical,
        }
    }

    /// The replay ring's events and payload bytes at this level.
    pub(crate) fn ring(self, limits: &HostLimits) -> (usize, usize) {
        let share = match self {
            Self::Normal => 1,
            Self::Warning => 4,
            Self::Critical => 16,
        };
        (
            limits.event_ring_capacity / share,
            limits.event_ring_bytes / share,
        )
    }
}

/// Idle SQLite caches, then the allocator's free pages.
pub(crate) fn release(pool: &DbPool) {
    release_sqlite_memory(pool);
    release_allocator_pages();
}

/// Returns the allocator's free pages `every` so often while `owner` lives.
pub(crate) async fn release_steadily<T>(owner: std::sync::Weak<T>, every: std::time::Duration) {
    loop {
        tokio::time::sleep(every).await;
        if owner.strong_count() == 0 {
            return;
        }
        let _ = tokio::task::spawn_blocking(release_allocator_pages).await;
    }
}

/// Empties the page cache of every idle pooled connection; returns how many.
/// One in use is left alone, and none is opened for this.
pub(crate) fn release_sqlite_memory(pool: &DbPool) -> usize {
    let idle = pool.state().idle_connections;
    let held: Vec<_> = (0..idle).map_while(|_| pool.try_get()).collect();
    held.iter()
        .filter(|connection| connection.execute_batch("PRAGMA shrink_memory").is_ok())
        .count()
}

/// Hands the allocator's free pages back to the system, which counts them
/// against the process until then.
#[cfg(target_vendor = "apple")]
pub(crate) fn release_allocator_pages() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: a null zone means every zone; a zero goal releases all it can.
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

/// Bionic's `M_PURGE` (API 28): the allocator returns its free pages.
#[cfg(target_os = "android")]
pub(crate) fn release_allocator_pages() {
    unsafe extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }
    const M_PURGE: std::ffi::c_int = -101;
    // SAFETY: mallopt takes no pointers; an allocator without M_PURGE returns 0.
    unsafe {
        mallopt(M_PURGE, 0);
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "android")))]
pub(crate) fn release_allocator_pages() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_map_to_pressure_and_the_ring_shrinks_with_it() {
        assert_eq!(MemoryPressure::from_level(-1), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_level(0), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_level(1), MemoryPressure::Warning);
        assert_eq!(MemoryPressure::from_level(7), MemoryPressure::Critical);
        let phone = HostLimits::phone_extension();
        assert_eq!(
            MemoryPressure::Normal.ring(&phone),
            (phone.event_ring_capacity, phone.event_ring_bytes)
        );
        assert!(MemoryPressure::Critical.ring(&phone).0 < MemoryPressure::Warning.ring(&phone).0);
    }

    #[test]
    fn only_idle_connections_are_shrunk() {
        let root = tempfile::tempdir().unwrap();
        // No idle floor, so the pool never opens one of its own mid-count.
        let config = ratspeak_db::PoolConfig {
            min_idle: Some(0),
            ..HostLimits::phone_extension().db_pool
        };
        let pool = ratspeak_db::init_pool_with(root.path(), config).unwrap();
        let busy = pool.get().unwrap();
        let idle = pool.get().unwrap();
        drop(idle);
        assert_eq!(release_sqlite_memory(&pool), 1);
        drop(busy);
        assert_eq!(release_sqlite_memory(&pool), 2);
        release_allocator_pages();
    }
}
