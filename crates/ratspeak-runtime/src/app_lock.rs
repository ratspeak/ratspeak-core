//! Whether the app is locked. Kept apart from an identity's session: the
//! network runs on, and only what apps may read and do changes.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ratspeak_api::app_lock::{AppLockChanged, DEFAULT_LOCK_MINUTES, LOCK_MINUTES};
use ratspeak_api::events;
use tokio::sync::Notify;

use crate::db;
use crate::state::{AppState, ContinuousInstant};
use crate::vault::opened;

const MINUTES_SETTING: &str = "app_lock_minutes";
const RESTART_ONLY: &str = "restart";
const ENDED_SETTING: &str = "app_passcode_ended";
/// Moving between the two apps is not being away.
const GRACE: Duration = Duration::from_secs(10);
/// A window on a computer can stay on screen with nobody there.
const COUNTS_IDLE: bool = !cfg!(any(target_os = "android", target_os = "ios"));

#[derive(Default)]
pub struct AppLock {
    inner: Mutex<Inner>,
    changed: Arc<Notify>,
}

struct Inner {
    passcode: bool,
    locked: bool,
    minutes: Option<u32>,
    visible: bool,
    /// When a window was last on screen, or last used.
    seen: ContinuousInstant,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            passcode: false,
            locked: false,
            minutes: Some(DEFAULT_LOCK_MINUTES),
            visible: false,
            seen: ContinuousInstant::now(),
        }
    }
}

impl Inner {
    /// How long after `seen` it locks; `None` while it does not.
    fn after(&self) -> Option<Duration> {
        let minutes = self.minutes.filter(|_| self.passcode && !self.locked)?;
        let away = Duration::from_secs(u64::from(minutes) * 60);
        if self.visible {
            (COUNTS_IDLE && minutes > 0).then_some(away)
        } else {
            Some(away.max(GRACE))
        }
    }

    fn left(&self, now: ContinuousInstant) -> Option<Duration> {
        let after = self.after()?;
        Some(after.saturating_sub(now.duration_since(self.seen)))
    }

    /// Lock if it is time to; whether it did.
    fn settle(&mut self, now: ContinuousInstant) -> bool {
        let due = self.left(now) == Some(Duration::ZERO);
        self.locked |= due;
        due
    }
}

impl AppLock {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The stored choice, or the default.
fn stored_minutes(setting: Option<&str>) -> Option<u32> {
    match setting {
        Some(RESTART_ONLY) => None,
        setting => Some(
            setting
                .and_then(|minutes| minutes.parse().ok())
                .filter(|minutes| LOCK_MINUTES.contains(minutes))
                .unwrap_or(DEFAULT_LOCK_MINUTES),
        ),
    }
}

/// What an identity's Auto-Lock becomes: the longest choice no longer than it.
fn folded_minutes(auto_lock_secs: u64) -> Option<u32> {
    let minutes = auto_lock_secs / 60;
    if auto_lock_secs == 0 {
        return None;
    }
    LOCK_MINUTES
        .iter()
        .copied()
        .rfind(|choice| u64::from(*choice) <= minutes)
}

impl AppState {
    /// Read the lock as the last host left it, blocking: open if only the
    /// host restarted while it was, locked in every other case.
    pub fn load_app_lock(&self) {
        let app_dir = &self.config.data_dir;
        let passcode = opened::has_passcode(app_dir).unwrap_or(false);
        let locked = passcode && opened::was_locked(app_dir).unwrap_or(true);
        let minutes = stored_minutes(db::get_setting(&self.db, MINUTES_SETTING).as_deref());
        *self.app_lock.inner() = Inner {
            passcode,
            locked,
            minutes,
            ..Inner::default()
        };
    }

    /// Lock in time while no command asks: alerts and open windows change.
    pub fn watch_app_lock(self: &Arc<Self>) {
        tokio::spawn(watch_app_lock(Arc::downgrade(self)));
    }

    pub fn app_has_passcode(&self) -> bool {
        self.app_lock.inner().passcode
    }

    pub fn app_lock_minutes(&self) -> Option<u32> {
        self.app_lock.inner().minutes
    }

    /// Whether the app is locked now. Time decides it here, not a timer, so
    /// one that slept through the wait is locked the moment it wakes.
    pub fn app_locked(&self) -> bool {
        let (locked, just) = {
            let mut inner = self.app_lock.inner();
            let just = inner.settle(ContinuousInstant::now());
            (inner.locked, just)
        };
        if just {
            self.app_lock_moved();
        }
        locked
    }

    /// [`Self::app_locked`] without announcing it, for one who holds a lock an
    /// event needs.
    pub fn app_lock_due(&self) -> bool {
        let inner = self.app_lock.inner();
        inner.locked || inner.left(ContinuousInstant::now()) == Some(Duration::ZERO)
    }

    pub fn app_windows_visible(&self, visible: bool) {
        // Before the return counts as being back.
        self.app_locked();
        {
            let mut inner = self.app_lock.inner();
            if inner.visible || visible {
                inner.seen = ContinuousInstant::now();
            }
            inner.visible = visible;
        }
        self.app_lock.changed.notify_one();
    }

    pub fn app_in_use(&self) {
        if !self.app_locked() {
            self.app_lock.inner().seen = ContinuousInstant::now();
        }
    }

    /// Lock now; nothing without a passcode.
    pub fn lock_app(&self) {
        {
            let mut inner = self.app_lock.inner();
            if !inner.passcode || inner.locked {
                return;
            }
            inner.locked = true;
        }
        self.app_lock_moved();
    }

    /// The passcode was typed, set (`passcode`), or ended.
    pub fn app_opened(&self, passcode: bool) {
        let was = {
            let mut inner = self.app_lock.inner();
            let was = (inner.passcode, inner.locked);
            inner.passcode = passcode;
            inner.locked = false;
            inner.seen = ContinuousInstant::now();
            was
        };
        self.app_lock.changed.notify_one();
        if passcode {
            self.set_app_passcode_ended(false);
        }
        if was != (passcode, false) {
            self.emit::<events::AppLockChanged>(&AppLockChanged {
                passcode,
                locked: false,
            });
        }
    }

    pub fn set_app_lock_minutes(&self, minutes: Option<u32>) -> Result<(), String> {
        let stored = minutes.map_or_else(|| RESTART_ONLY.to_owned(), |m| m.to_string());
        db::try_set_setting(&self.db, MINUTES_SETTING, &stored).map_err(|e| e.to_string())?;
        self.app_lock.inner().minutes = minutes;
        self.app_lock.changed.notify_one();
        Ok(())
    }

    /// An identity's PIN became the passcode, so its Auto-Lock choice becomes
    /// the app's, unless one was made here.
    pub fn fold_auto_lock(&self) {
        if db::get_setting(&self.db, MINUTES_SETTING).is_some() {
            return;
        }
        let Some(secs) = db::get_setting(&self.db, "hardware_session_timeout")
            .and_then(|secs| secs.parse::<u64>().ok())
        else {
            // Never chosen was off.
            let _ = self.set_app_lock_minutes(None);
            return;
        };
        let _ = self.set_app_lock_minutes(folded_minutes(secs));
    }

    /// A recovery phrase ended the passcode, until there is a new one.
    pub fn set_app_passcode_ended(&self, ended: bool) {
        if self.app_passcode_ended() != ended {
            let _ = db::try_set_setting(&self.db, ENDED_SETTING, if ended { "1" } else { "" });
        }
    }

    pub fn app_passcode_ended(&self) -> bool {
        db::get_setting(&self.db, ENDED_SETTING).as_deref() == Some("1")
    }

    fn app_lock_moved(&self) {
        self.app_lock.changed.notify_one();
        self.browser_access.invalidate();
        let app_dir = self.config.data_dir.clone();
        let keep = move || {
            if let Err(error) = opened::set_locked(&app_dir, true) {
                tracing::warn!(
                    reason = "lock_not_kept",
                    kind = error.kind(),
                    "a host that restarts now asks for the passcode"
                );
                let _ = opened::forget_unlocked(&app_dir);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(keep)),
            Err(_) => keep(),
        }
        tracing::info!("the app locked");
        self.emit::<events::AppLockChanged>(&AppLockChanged {
            passcode: true,
            locked: true,
        });
    }
}

async fn watch_app_lock(state: Weak<AppState>) {
    loop {
        let Some(live) = state.upgrade() else {
            return;
        };
        live.app_locked();
        let left = live.app_lock.inner().left(ContinuousInstant::now());
        let changed = Arc::clone(&live.app_lock.changed);
        // A stopped host's profile is free once nothing holds its state.
        drop(live);
        let wait = left.unwrap_or(Duration::from_secs(3600));
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = changed.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: Option<u32>, visible: bool) -> Inner {
        Inner {
            passcode: true,
            minutes,
            visible,
            ..Inner::default()
        }
    }

    #[test]
    fn it_locks_once_away_as_long_as_chosen() {
        for (minutes, secs) in [(0, 10), (5, 300), (60, 3600)] {
            let mut inner = at(Some(minutes), false);
            let seen = inner.seen;
            assert!(!inner.settle(seen + Duration::from_secs(secs - 1)));
            assert!(inner.settle(seen + Duration::from_secs(secs)));
            assert!(inner.locked);
            assert!(!inner.settle(seen + Duration::from_secs(secs)));
        }
        assert_eq!(at(None, false).after(), None);
    }

    #[test]
    fn a_window_nobody_uses_counts_as_away_on_a_computer() {
        assert_eq!(at(Some(5), true).after(), Some(Duration::from_secs(300)));
        assert_eq!(at(Some(0), true).after(), None);
    }

    #[test]
    fn nothing_locks_without_a_passcode() {
        let inner = Inner::default();
        assert_eq!(inner.after(), None);
    }

    #[test]
    fn an_auto_lock_choice_folds_to_the_nearest_shorter_one() {
        for (secs, minutes) in [
            (0, None),
            (60, Some(0)),
            (300, Some(5)),
            (900, Some(10)),
            (1800, Some(30)),
            (7200, Some(60)),
        ] {
            assert_eq!(folded_minutes(secs), minutes, "{secs}");
        }
    }

    #[test]
    fn an_unknown_stored_choice_is_the_default() {
        assert_eq!(stored_minutes(None), Some(5));
        assert_eq!(stored_minutes(Some("7")), Some(5));
        assert_eq!(stored_minutes(Some("0")), Some(0));
        assert_eq!(stored_minutes(Some("restart")), None);
    }
}
