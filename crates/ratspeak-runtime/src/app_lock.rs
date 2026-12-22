//! Whether the app is locked. Kept apart from an identity's session: the
//! network runs on, and only what apps may read and do changes.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ratspeak_api::app_lock::{AppLockChanged, DEFAULT_LOCK_MINUTES, LOCK_MINUTES};
use ratspeak_api::events;
use tokio::sync::Notify;

use crate::db;
use crate::state::{AppState, ContinuousInstant};
use crate::vault::boot;
use crate::vault::opened::{self, Left};

const MINUTES_SETTING: &str = "app_lock_minutes";
const RESTART_ONLY: &str = "restart";
const ENDED_SETTING: &str = "app_passcode_ended";
const KEYS_SETTING: &str = "app_lock_keys";
const TYPED_AT_SETTING: &str = "app_passcode_typed_at";
const TYPED_ONLY_SETTING: &str = "app_lock_typed_only";
/// The device's uptime when the app was last seen, in seconds; empty while a
/// window is on screen. A host may stop with its window, as on an iPhone.
const SEEN_SETTING: &str = "app_lock_seen";
/// Typed at least this often, so it isn't forgotten.
const TYPE_AGAIN_SECS: u64 = 14 * 24 * 60 * 60;
const CHALLENGE_LASTS: Duration = Duration::from_secs(120);
/// Each app has one; a reinstalled app leaves its old one behind.
const MAX_KEYS: usize = 8;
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
    challenge: Option<([u8; 32], ContinuousInstant)>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            passcode: false,
            locked: false,
            minutes: Some(DEFAULT_LOCK_MINUTES),
            visible: false,
            seen: ContinuousInstant::now(),
            challenge: None,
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

    /// Lock a host that starts now if the app was `away` long enough, or if
    /// the last one ended without saying; whether it did.
    fn settle_after(&mut self, away: Option<Duration>) -> bool {
        let now = ContinuousInstant::now();
        if self.locked || self.after().is_none() {
            return false;
        }
        match away.map(|away| now.checked_sub(away)) {
            Some(Some(seen)) => {
                self.seen = seen;
                self.settle(now)
            }
            _ => {
                self.locked = true;
                true
            }
        }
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
    /// host restarted while it was, or if the passcode was just typed to start
    /// this one, and locked in every other case.
    pub fn load_app_lock(&self) {
        let app_dir = &self.config.data_dir;
        let passcode = opened::has_passcode(app_dir).unwrap_or(false);
        let left = opened::was_left(app_dir).unwrap_or(Left::Locked);
        // Once: from here on it is only open.
        let typed = passcode
            && left == Left::Typed
            && opened::key(app_dir).is_ok()
            && opened::set_left(app_dir, Left::Open).is_ok();
        let locked = passcode
            && !typed
            && (left != Left::Open
                || db::get_setting(&self.db, TYPED_ONLY_SETTING).as_deref() == Some("1"));
        let away = db::get_setting(&self.db, SEEN_SETTING)
            .and_then(|secs| secs.parse::<u64>().ok())
            .map(|secs| boot::uptime().saturating_sub(Duration::from_secs(secs)));
        let mut inner = Inner {
            passcode,
            locked,
            minutes: stored_minutes(db::get_setting(&self.db, MINUTES_SETTING).as_deref()),
            ..Inner::default()
        };
        if !typed && inner.settle_after(away) {
            keep_locked(app_dir);
        }
        *self.app_lock.inner() = inner;
        if typed {
            self.app_opened(true);
        }
    }

    /// Keep when the app was last seen, for a host that starts after this one.
    pub fn keep_app_lock_seen(&self) {
        let ago = {
            let inner = self.app_lock.inner();
            if !inner.passcode {
                return;
            }
            if inner.visible && !COUNTS_IDLE {
                Duration::ZERO
            } else {
                ContinuousInstant::now().duration_since(inner.seen)
            }
        };
        let seen = boot::uptime().saturating_sub(ago).as_secs();
        self.keep(SEEN_SETTING, &seen.to_string());
    }

    /// The same on every change, or that a window is on screen now.
    fn note_app_lock_seen(&self) {
        let (passcode, visible) = {
            let inner = self.app_lock.inner();
            (inner.passcode, inner.visible)
        };
        if !visible {
            self.keep_app_lock_seen();
        } else if passcode {
            self.keep(SEEN_SETTING, "");
        }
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
        let moved = {
            let mut inner = self.app_lock.inner();
            if inner.visible || visible {
                inner.seen = ContinuousInstant::now();
            }
            std::mem::replace(&mut inner.visible, visible) != visible
        };
        if moved {
            self.note_app_lock_seen();
        }
        self.app_lock.changed.notify_one();
    }

    pub fn app_in_use(&self) {
        if !self.app_locked() {
            self.app_lock.inner().seen = ContinuousInstant::now();
        }
    }

    /// Lock now, and until the passcode is typed; nothing without one.
    pub fn lock_app(&self) {
        if self.app_has_passcode() {
            self.keep(TYPED_ONLY_SETTING, "1");
        }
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
        if passcode {
            self.keep(TYPED_AT_SETTING, &unix_secs().to_string());
        } else {
            self.keep(KEYS_SETTING, "");
        }
        self.keep(TYPED_ONLY_SETTING, "");
        self.app_lock_opened(passcode);
    }

    fn app_lock_opened(&self, passcode: bool) {
        let was = {
            let mut inner = self.app_lock.inner();
            let was = (inner.passcode, inner.locked);
            inner.passcode = passcode;
            inner.locked = false;
            inner.seen = ContinuousInstant::now();
            was
        };
        self.note_app_lock_seen();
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

    fn keep(&self, setting: &str, value: &str) {
        if db::get_setting(&self.db, setting).unwrap_or_default() != value {
            let _ = db::try_set_setting(&self.db, setting, value);
        }
    }

    /// The apps' keys, while a face or finger may open the lock.
    fn app_lock_keys(&self) -> Option<Vec<String>> {
        serde_json::from_str(&db::get_setting(&self.db, KEYS_SETTING)?).ok()
    }

    pub fn app_lock_biometrics(&self) -> bool {
        self.app_lock_keys().is_some()
    }

    pub fn set_app_lock_biometrics(&self, on: bool) {
        if !on {
            self.keep(KEYS_SETTING, "");
        } else if !self.app_lock_biometrics() {
            self.keep(KEYS_SETTING, "[]");
        }
    }

    /// False while a face or finger may not open the lock.
    pub fn add_app_lock_key(&self, key: String) -> bool {
        let Some(mut keys) = self.app_lock_keys() else {
            return false;
        };
        if !keys.contains(&key) {
            keys.push(key);
            keys.drain(..keys.len().saturating_sub(MAX_KEYS));
            self.keep(KEYS_SETTING, &serde_json::json!(keys).to_string());
        }
        true
    }

    /// Whether an app's key opens it now, or only the passcode does.
    pub fn app_lock_takes_a_key(&self) -> bool {
        let typed_at = db::get_setting(&self.db, TYPED_AT_SETTING)
            .and_then(|secs| secs.parse::<u64>().ok())
            .unwrap_or(0);
        self.app_lock_keys().is_some_and(|keys| !keys.is_empty())
            && db::get_setting(&self.db, TYPED_ONLY_SETTING).as_deref() != Some("1")
            && typed_recently(typed_at, unix_secs())
    }

    pub fn app_lock_challenge(&self) -> [u8; 32] {
        let challenge = rns_crypto::random::random_32();
        self.app_lock.inner().challenge = Some((challenge, ContinuousInstant::now()));
        challenge
    }

    /// Open the lock if `signed` accepts the last challenge, which it uses up.
    pub fn open_app_lock_with(&self, key: &str, signed: impl FnOnce(&[u8; 32]) -> bool) -> bool {
        let challenge = self.app_lock.inner().challenge.take();
        let known = self
            .app_lock_keys()
            .is_some_and(|keys| keys.iter().any(|kept| kept == key));
        let opens = known
            && self.app_lock_takes_a_key()
            && challenge.is_some_and(|(challenge, asked)| {
                ContinuousInstant::now().duration_since(asked) < CHALLENGE_LASTS
                    && signed(&challenge)
            });
        if opens {
            self.app_lock_opened(true);
        }
        opens
    }

    fn app_lock_moved(&self) {
        self.app_lock.changed.notify_one();
        self.browser_access.invalidate();
        let app_dir = self.config.data_dir.clone();
        let keep = move || keep_locked(&app_dir);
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

/// The next host starts locked.
fn keep_locked(app_dir: &Path) {
    if let Err(error) = opened::set_left(app_dir, Left::Locked) {
        tracing::warn!(
            reason = "lock_not_kept",
            kind = error.kind(),
            "a host that restarts now asks for the passcode"
        );
        let _ = opened::forget_unlocked(app_dir);
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A clock set back before `typed_at` counts as long ago.
fn typed_recently(typed_at: u64, now: u64) -> bool {
    now.checked_sub(typed_at)
        .is_some_and(|ago| ago < TYPE_AGAIN_SECS)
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
    fn a_host_that_starts_counts_the_time_there_was_none() {
        for (minutes, away, locks) in [
            (Some(0), Some(5), false),
            (Some(0), Some(11), true),
            (Some(5), Some(200), false),
            (Some(5), Some(301), true),
            (Some(5), None, true),
            (None, Some(90_000), false),
            (None, None, false),
        ] {
            let mut inner = at(minutes, false);
            let away = away.map(Duration::from_secs);
            assert_eq!(inner.settle_after(away), locks, "{minutes:?} {away:?}");
            assert_eq!(inner.locked, locks);
        }
        let mut open = at(None, false);
        open.passcode = false;
        assert!(!open.settle_after(None));
    }

    #[test]
    fn a_window_nobody_uses_counts_as_away_on_a_computer() {
        assert_eq!(at(Some(5), true).after(), Some(Duration::from_secs(300)));
        assert_eq!(at(Some(0), true).after(), None);
    }

    #[test]
    fn the_passcode_is_due_after_two_weeks_or_a_clock_set_back() {
        let typed = 1_800_000_000;
        assert!(typed_recently(typed, typed));
        assert!(typed_recently(typed, typed + TYPE_AGAIN_SECS - 1));
        assert!(!typed_recently(typed, typed + TYPE_AGAIN_SECS));
        assert!(!typed_recently(typed, typed - 1));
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
