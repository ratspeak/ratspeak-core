//! The passcode's way in: the device's secret and the stretched passcode
//! together, in place of the device's secret alone. A copied file cannot be
//! guessed at anywhere else, and on this device wrong ones wait.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use super::*;
use crate::{VaultError, VaultParams, stretch::Stretch};

const PASSCODE: &str = "passcode";
const SALT_LEN: usize = 16;
/// How many wrong passcodes were typed, in `.ratspeak/` and in the keystore.
const MISSES_FILE: &str = "passcode.misses";
pub const MIN_PASSCODE_CHARS: usize = 6;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// How long the miss that made `count` waits.
pub fn wait_after(count: u32) -> Duration {
    Duration::from_secs(match count {
        0..=2 => 0,
        3 => 10 * MINUTE,
        4 => HOUR,
        5 => DAY,
        6 => 7 * DAY,
        _ => 30 * DAY,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum PasscodeError {
    /// Not it. `wait` is zero while another try is free.
    #[error("wrong passcode")]
    Wrong { misses: u32, wait: Duration },
    /// Not looked at: this much longer first.
    #[error("too many wrong passcodes")]
    Wait { misses: u32, wait: Duration },
    #[error("a passcode has at least {MIN_PASSCODE_CHARS} characters")]
    TooShort,
    #[error("that passcode is one of the first anyone would try")]
    TooCommon,
    #[error("the profile has no passcode")]
    NoPasscode,
    /// It could not be checked, and does not count as a try.
    #[error("{0}")]
    Unchecked(VaultError),
    #[error("{0}")]
    Key(#[from] ProfileKeyError),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PasscodeWay {
    pub(super) store: String,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
    salt: String,
    /// Tells the device's secret from another without the passcode.
    check: String,
    pub(super) sealed: String,
}

impl PasscodeWay {
    pub(super) fn holds(&self, secret: &[u8]) -> bool {
        self.check == check(secret)
    }

    fn params(&self) -> VaultParams {
        VaultParams {
            m_cost: self.m_cost,
            t_cost: self.t_cost,
            p_cost: self.p_cost,
        }
    }
}

fn check(secret: &[u8]) -> String {
    hex::encode(*derive::<16>(secret, "ratspeak/passcode-secret/v1"))
}

fn stretch(passcode: &str, salt: &str, params: VaultParams) -> Result<Stretched, PasscodeError> {
    let salt = hex::decode(salt)
        .ok()
        .filter(|salt| salt.len() == SALT_LEN)
        .ok_or_else(|| ProfileKeyError::Damaged("the passcode's salt".into()))?;
    let params = params.checked().map_err(PasscodeError::Unchecked)?;
    let memory = Stretch::reserve(params).map_err(PasscodeError::Unchecked)?;
    Ok(Stretched {
        salt,
        memory,
        passcode: Zeroizing::new(passcode.into()),
    })
}

/// A derivation whose memory is already held, so it cannot fail for room.
struct Stretched {
    salt: Vec<u8>,
    memory: Stretch,
    passcode: Zeroizing<String>,
}

impl Stretched {
    fn run(self) -> Result<Zeroizing<Vec<u8>>, PasscodeError> {
        self.memory
            .run(&self.passcode, &self.salt)
            .map(|key| Zeroizing::new(key.to_vec()))
            .map_err(PasscodeError::Unchecked)
    }
}

fn both(secret: &[u8], stretched: &[u8]) -> Zeroizing<Vec<u8>> {
    Zeroizing::new([secret, stretched].concat())
}

/// Refused when choosing one, never when typing one: an old PIN may be any.
pub fn acceptable(passcode: &str) -> Result<(), PasscodeError> {
    crate::validate_passcode(passcode).map_err(PasscodeError::Unchecked)?;
    let chars: Vec<char> = passcode.chars().collect();
    if chars.len() < MIN_PASSCODE_CHARS {
        return Err(PasscodeError::TooShort);
    }
    let step = |by: i64| {
        chars
            .windows(2)
            .all(|pair| i64::from(pair[1] as u32) - i64::from(pair[0] as u32) == by)
    };
    let half = chars.len() / 2;
    let repeated = (1..=half).any(|len| {
        chars.len().is_multiple_of(len) && chars.chunks(len).all(|part| part == &chars[..len])
    });
    const COMMON: [&str; 8] = [
        "123321", "112233", "654123", "159753", "147258", "password", "qwerty", "letmein",
    ];
    if step(0) || step(1) || step(-1) || (repeated && half <= 4) {
        return Err(PasscodeError::TooCommon);
    }
    if COMMON.contains(&passcode.to_lowercase().as_str()) {
        return Err(PasscodeError::TooCommon);
    }
    Ok(())
}

/// Whether a passcode opens the profile.
pub fn is_set(app_dir: &Path) -> Result<bool, ProfileKeyError> {
    Ok(load(app_dir)?.is_some_and(|file| file.passcode.is_some()))
}

/// Only `passcode`, on this device, opens the profile from now on. The caller
/// has judged it [`acceptable`], or it is a PIN someone already uses.
pub fn set(
    app_dir: &Path,
    key: &ProfileKey,
    passcode: &str,
    keystore: &dyn Keystore,
) -> Result<(), PasscodeError> {
    crate::validate_passcode(passcode).map_err(PasscodeError::Unchecked)?;
    let _changing = changing();
    let file = load_existing(app_dir)?;
    let salt = hex::encode(random::random_bytes(SALT_LEN));
    let params = VaultParams::recommended();
    let stretched = stretch(passcode, &salt, params)?.run()?;
    seal(app_dir, file, key, &stretched, &salt, params, keystore)?;
    clear_misses(app_dir, keystore)?;
    Ok(())
}

fn seal(
    app_dir: &Path,
    mut file: KeyFile,
    key: &ProfileKey,
    stretched: &[u8],
    salt: &str,
    params: VaultParams,
    keystore: &dyn Keystore,
) -> Result<(), ProfileKeyError> {
    let next = NextSecret::begin(&file, keystore)?;
    file.device = None;
    file.passcode = Some(PasscodeWay {
        store: keystore.name().into(),
        m_cost: params.m_cost,
        t_cost: params.t_cost,
        p_cost: params.p_cost,
        salt: salt.into(),
        check: check(&next.secret),
        sealed: wrap(key, &both(&next.secret, stretched), PASSCODE, &file.profile),
    });
    store(app_dir, &file)?;
    let file = load_existing(app_dir)?;
    let way = file.passcode.as_ref().ok_or(ProfileKeyError::WrongKey)?;
    let secret = held_secret(&file, keystore)?;
    let opened = unwrap(
        &way.sealed,
        &both(&secret, stretched),
        PASSCODE,
        &file.profile,
    )?;
    if *opened.0 != *key.0 {
        return Err(ProfileKeyError::WrongKey);
    }
    next.settle(&file, keystore);
    Ok(())
}

/// The device opens the profile by itself again.
pub fn remove(
    app_dir: &Path,
    key: &ProfileKey,
    keystore: &dyn Keystore,
) -> Result<(), ProfileKeyError> {
    let _changing = changing();
    set_device(app_dir, load_existing(app_dir)?, key, keystore)
}

/// The key of a profile whose passcode was typed since the device started, so
/// a host that only restarts does not ask again. It opens with this device's
/// secret and this boot's id together, and neither the id nor a use for the
/// file outlasts the boot.
const OPENED_FILE: &str = "passcode.opened";

/// Its two ways to be wrapped say whether the app was locked.
const fn opened_way(locked: bool) -> &'static str {
    if locked { "opened-locked" } else { "opened" }
}

pub fn keep_opened(
    app_dir: &Path,
    key: &ProfileKey,
    locked: bool,
    keystores: &[&dyn Keystore],
    boot: &[u8],
) -> Result<(), ProfileKeyError> {
    let file = load_existing(app_dir)?;
    let Some(way) = &file.passcode else {
        return forget_opened(app_dir);
    };
    let secret = held_secret(&file, store_named(keystores, &way.store)?)?;
    let sealed = wrap(key, &both(&secret, boot), opened_way(locked), &file.profile);
    durable_write(&app_dir.join(OPENED_FILE), sealed.as_bytes()).map_err(io::Error::other)?;
    Ok(())
}

/// The key [`keep_opened`] kept, and whether the app was locked. One from
/// before the device restarted is deleted.
pub fn opened(
    app_dir: &Path,
    keystores: &[&dyn Keystore],
    boot: &[u8],
) -> Result<Option<(ProfileKey, bool)>, ProfileKeyError> {
    let Some(sealed) = read_file_bounded(&app_dir.join(OPENED_FILE), 4096)? else {
        return Ok(None);
    };
    let file = load_existing(app_dir)?;
    if let Some(way) = &file.passcode
        && let Ok(sealed) = std::str::from_utf8(&sealed)
    {
        let secret = held_secret(&file, store_named(keystores, &way.store)?)?;
        let with = both(&secret, boot);
        for locked in [false, true] {
            if let Ok(key) = unwrap(sealed, &with, opened_way(locked), &file.profile) {
                return Ok(Some((key, locked)));
            }
        }
    }
    forget_opened(app_dir)?;
    Ok(None)
}

pub fn forget_opened(app_dir: &Path) -> Result<(), ProfileKeyError> {
    match std::fs::remove_file(app_dir.join(OPENED_FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// How long until another passcode can be tried, and how many were wrong.
/// `up` is the time since this device started ([`crate::opened::uptime`]).
pub fn waiting(
    app_dir: &Path,
    keystores: &[&dyn Keystore],
    up: Duration,
) -> Result<(u32, Duration), PasscodeError> {
    let _changing = changing();
    let file = load_existing(app_dir)?;
    let way = file.passcode.as_ref().ok_or(PasscodeError::NoPasscode)?;
    let keystore = store_named(keystores, &way.store)?;
    let misses = Misses::load(app_dir, &file, keystore)?;
    let now = misses.at(up);
    if now != misses && misses.left() > Duration::ZERO {
        now.save(app_dir, &file, keystore)?;
    }
    Ok((now.count, now.left()))
}

/// Open the profile with a passcode someone typed. A try is counted before it
/// is looked at, so ending the app does not give another.
pub fn open(
    app_dir: &Path,
    keystores: &[&dyn Keystore],
    passcode: &str,
    up: Duration,
) -> Result<ProfileKey, PasscodeError> {
    crate::validate_passcode(passcode).map_err(PasscodeError::Unchecked)?;
    let _changing = changing();
    let file = load_existing(app_dir)?;
    let way = file.passcode.as_ref().ok_or(PasscodeError::NoPasscode)?;
    let keystore = store_named(keystores, &way.store)?;
    let before = Misses::load(app_dir, &file, keystore)?.at(up);
    if before.left() > Duration::ZERO {
        before.save(app_dir, &file, keystore)?;
        return Err(PasscodeError::Wait {
            misses: before.count,
            wait: before.left(),
        });
    }
    let (secret, from) = find_secret(app_dir, &file, keystore)?;
    if tried(&file.profile, passcode) {
        return Err(PasscodeError::Wrong {
            misses: before.count,
            wait: Duration::ZERO,
        });
    }
    let ready = stretch(passcode, &way.salt, way.params())?;
    let missed = before.missed(up);
    missed.save(app_dir, &file, keystore)?;
    let opened = ready.run().and_then(|stretched| {
        let key = unwrap(
            &way.sealed,
            &both(&secret, &stretched),
            PASSCODE,
            &file.profile,
        )?;
        Ok((key, stretched))
    });
    let (key, stretched) = match opened {
        Ok(opened) => opened,
        Err(PasscodeError::Key(ProfileKeyError::WrongKey)) => {
            remember_wrong(&file.profile, passcode);
            return Err(PasscodeError::Wrong {
                misses: missed.count,
                wait: missed.left(),
            });
        }
        Err(error) => {
            before.save(app_dir, &file, keystore)?;
            return Err(error);
        }
    };
    if let Err(error) = clear_misses(app_dir, keystore) {
        tracing::warn!(
            reason = "misses_not_cleared",
            kind = error.kind(),
            "the count of wrong passcodes stays"
        );
    }
    let kept = match from {
        Found::Here => {
            keep_synced(&file, &secret, keystore);
            Ok(())
        }
        // Another device's own copy: this one gets a secret of its own.
        Found::Synced => {
            let (salt, params) = (way.salt.clone(), way.params());
            seal(app_dir, file, &key, &stretched, &salt, params, keystore)
        }
    };
    if let Err(error) = kept {
        tracing::warn!(
            reason = "synced_key_not_kept",
            kind = error.kind(),
            "the keystore did not take the synced key; the next start tries again"
        );
    }
    Ok(key)
}

enum Found {
    Here,
    Synced,
}

/// The device's secret: from its keystore, a protected backup, or iCloud.
fn find_secret(
    app_dir: &Path,
    file: &KeyFile,
    keystore: &dyn Keystore,
) -> Result<(Zeroizing<Vec<u8>>, Found), ProfileKeyError> {
    match held_secret(file, keystore) {
        Err(ProfileKeyError::NotOnThisDevice) => {}
        held => {
            let held = held?;
            remove_restored(app_dir);
            return Ok((held, Found::Here));
        }
    }
    if let Some(secret) = restored_secret(app_dir, file)? {
        keep_restored(app_dir, file, &secret, keystore);
        return Ok((secret, Found::Here));
    }
    let id = file.way_id().ok_or(ProfileKeyError::NotOnThisDevice)?;
    let copy = keystore
        .synced()
        .and_then(|synced| synced.read(&file.profile, &id).ok())
        .filter(|secret| file.opened_by(secret))
        .ok_or(ProfileKeyError::NotOnThisDevice)?;
    Ok((copy, Found::Synced))
}

/// Wrong passcodes since the last right one, and how much of their wait has
/// passed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Misses {
    count: u32,
    waited: u64,
    /// The device's uptime when `waited` was right.
    up: u64,
}

impl Misses {
    fn left(&self) -> Duration {
        wait_after(self.count).saturating_sub(Duration::from_secs(self.waited))
    }

    /// Time is only ever credited from the device's uptime, never its clock.
    /// An uptime that went back is a restart: what it says now has passed
    /// since then, so no restart shortens a wait.
    fn at(&self, up: Duration) -> Self {
        let up = up.as_secs();
        let passed = up.checked_sub(self.up).unwrap_or(up);
        Self {
            count: self.count,
            waited: self.waited.saturating_add(passed),
            up,
        }
    }

    fn missed(&self, up: Duration) -> Self {
        Self {
            count: self.count.saturating_add(1),
            waited: 0,
            up: up.as_secs(),
        }
    }

    /// The stricter of the two records: a restored file does not undo a miss.
    fn load(
        app_dir: &Path,
        file: &KeyFile,
        keystore: &dyn Keystore,
    ) -> Result<Self, ProfileKeyError> {
        let read = |bytes: &[u8]| serde_json::from_slice::<Self>(bytes).ok();
        let beside = read_file_bounded(&app_dir.join(MISSES_FILE), 1024)?;
        let kept = if keystore.keeps_counts() {
            match keystore.read(&misses_name(&file.profile)) {
                Ok(kept) => read(&kept),
                Err(KeystoreError::Missing) => None,
                Err(KeystoreError::Unavailable(why)) => {
                    return Err(ProfileKeyError::KeystoreUnavailable(why));
                }
            }
        } else {
            None
        };
        Ok(beside
            .as_deref()
            .and_then(read)
            .into_iter()
            .chain(kept)
            .max_by_key(|misses| (misses.count, std::cmp::Reverse(misses.waited)))
            .unwrap_or_default())
    }

    fn save(
        &self,
        app_dir: &Path,
        file: &KeyFile,
        keystore: &dyn Keystore,
    ) -> Result<(), ProfileKeyError> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        durable_write(&app_dir.join(MISSES_FILE), &bytes).map_err(io::Error::other)?;
        if keystore.keeps_counts() {
            keystore
                .write(&misses_name(&file.profile), &bytes)
                .map_err(|error| ProfileKeyError::KeystoreUnavailable(error.to_string()))?;
        }
        Ok(())
    }
}

fn misses_name(profile: &str) -> String {
    format!("{profile}-misses")
}

/// The passcode was right, changed, or removed.
pub(super) fn clear_misses(app_dir: &Path, keystore: &dyn Keystore) -> Result<(), ProfileKeyError> {
    let Some(file) = load(app_dir)? else {
        return Ok(());
    };
    if file.passcode.is_none() {
        forget_opened(app_dir)?;
    }
    forget_wrong(&file.profile);
    if keystore.keeps_counts() {
        match keystore.delete(&misses_name(&file.profile)) {
            Ok(()) | Err(KeystoreError::Missing) => {}
            Err(KeystoreError::Unavailable(why)) => {
                return Err(ProfileKeyError::KeystoreUnavailable(why));
            }
        }
    }
    match std::fs::remove_file(app_dir.join(MISSES_FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Wrong passcodes typed to this process, as nothing it could be read from:
/// the same one again is not another miss.
fn wrong() -> std::sync::MutexGuard<'static, Vec<(String, [u8; 32])>> {
    static WRONG: Mutex<Vec<(String, [u8; 32])>> = Mutex::new(Vec::new());
    WRONG.lock().unwrap_or_else(PoisonError::into_inner)
}

fn mark(passcode: &str) -> [u8; 32] {
    static HERE: OnceLock<[u8; 32]> = OnceLock::new();
    let here = HERE.get_or_init(random::random_32);
    let keyed = Zeroizing::new([&here[..], passcode.as_bytes()].concat());
    rns_crypto::sha::sha256(&keyed)
}

fn tried(profile: &str, passcode: &str) -> bool {
    let mark = mark(passcode);
    wrong()
        .iter()
        .any(|(of, seen)| of == profile && *seen == mark)
}

fn remember_wrong(profile: &str, passcode: &str) {
    wrong().push((profile.into(), mark(passcode)));
}

fn forget_wrong(profile: &str) {
    wrong().retain(|(of, _)| of != profile);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Cloud, Memory, backed_up, profile};
    use super::*;

    const RIGHT: &str = "tidal-88";
    const HOURS: fn(u64) -> Duration = |hours| Duration::from_secs(hours * HOUR);

    fn locked() -> (tempfile::TempDir, Memory, ProfileKey) {
        let (dir, store, key) = profile();
        set(dir.path(), &key, RIGHT, &store).unwrap();
        (dir, store, key)
    }

    fn miss(dir: &Path, store: &Memory, passcode: &str, up: Duration) -> (u32, Duration) {
        match open(dir, &[store], passcode, up) {
            Err(PasscodeError::Wrong { misses, wait }) => (misses, wait),
            other => panic!("{other:?}"),
        }
    }

    fn waits(dir: &Path, store: &Memory, passcode: &str, up: Duration) -> Duration {
        match open(dir, &[store], passcode, up) {
            Err(PasscodeError::Wait { wait, .. }) => wait,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_the_passcode_on_this_device_opens_the_profile() {
        let (dir, store, key) = locked();
        let up = HOURS(1);
        assert!(is_set(dir.path()).unwrap());
        assert!(matches!(
            super::super::open(dir.path(), &[&store]),
            Err(ProfileKeyError::PasscodeNeeded)
        ));
        assert_eq!(*open(dir.path(), &[&store], RIGHT, up).unwrap().0, *key.0);
        // The files alone, with the right passcode.
        assert!(matches!(
            open(
                backed_up(dir.path()).path(),
                &[&Memory::default()],
                RIGHT,
                up
            ),
            Err(PasscodeError::Key(ProfileKeyError::NotOnThisDevice))
        ));
    }

    #[test]
    fn an_older_key_file_opens_nothing_once_a_passcode_is_set_changed_or_removed() {
        let (dir, store, key) = profile();
        let before = backed_up(dir.path());
        set(dir.path(), &key, RIGHT, &store).unwrap();
        assert!(super::super::open(before.path(), &[&store]).is_err());

        let first = backed_up(dir.path());
        set(dir.path(), &key, "another-1", &store).unwrap();
        assert!(open(first.path(), &[&store], RIGHT, HOURS(1)).is_err());
        assert_eq!(miss(dir.path(), &store, RIGHT, HOURS(1)).0, 1);
        open(dir.path(), &[&store], "another-1", HOURS(1)).unwrap();

        let second = backed_up(dir.path());
        remove(dir.path(), &key, &store).unwrap();
        assert!(open(second.path(), &[&store], "another-1", HOURS(1)).is_err());
        let opened = super::super::open(dir.path(), &[&store]).unwrap().unwrap();
        assert_eq!(*opened.0, *key.0);
    }

    #[test]
    fn a_change_stopped_before_its_file_was_written_still_opens() {
        let (dir, store, key) = locked();
        let file = load_existing(dir.path()).unwrap();
        NextSecret::begin(&file, &store).unwrap();
        for _ in 0..2 {
            open(dir.path(), &[&store], RIGHT, HOURS(1)).unwrap();
        }
        set(dir.path(), &key, "another-1", &store).unwrap();
        open(dir.path(), &[&store], "another-1", HOURS(1)).unwrap();
    }

    #[test]
    fn wrong_passcodes_wait_longer_and_longer_and_the_right_one_clears_them() {
        let (dir, store, _) = locked();
        let mut up = HOURS(1);
        for (count, wait) in [
            (1, 0),
            (2, 0),
            (3, 10 * MINUTE),
            (4, HOUR),
            (5, DAY),
            (6, 7 * DAY),
            (7, 30 * DAY),
            (8, 30 * DAY),
        ] {
            let wait = Duration::from_secs(wait);
            assert_eq!(
                miss(dir.path(), &store, &format!("wrong-{count}"), up),
                (count, wait)
            );
            if !wait.is_zero() {
                // Not even the right one.
                let early = up + wait - Duration::from_secs(1);
                assert_eq!(
                    waits(dir.path(), &store, RIGHT, early),
                    Duration::from_secs(1)
                );
            }
            up += wait;
        }
        open(dir.path(), &[&store], RIGHT, up).unwrap();
        assert_eq!(
            waiting(dir.path(), &[&store], up).unwrap(),
            (0, Duration::ZERO)
        );
        assert_eq!(miss(dir.path(), &store, "wrong-1", up).0, 1);
    }

    #[test]
    fn the_same_wrong_passcode_counts_once() {
        let (dir, store, _) = locked();
        for _ in 0..4 {
            assert_eq!(
                miss(dir.path(), &store, "wrong-1", HOURS(1)),
                (1, Duration::ZERO)
            );
        }
    }

    #[test]
    fn neither_a_restart_nor_an_old_file_shortens_a_wait() {
        let (dir, store, _) = locked();
        let fresh = backed_up(dir.path());
        for count in 1..=4 {
            miss(
                dir.path(),
                &store,
                &format!("wrong-{count}"),
                HOURS(100 + count),
            );
        }
        // An hour to wait; 20 minutes pass, and the device restarts twice.
        let minutes = |minutes| Duration::from_secs(minutes * MINUTE);
        let left = |up| waiting(dir.path(), &[&store], up).unwrap().1;
        assert_eq!(left(HOURS(104) + minutes(20)), minutes(40));
        assert_eq!(left(minutes(5)), minutes(35));
        assert_eq!(left(minutes(1)), minutes(34));
        assert_eq!(left(minutes(1)), minutes(34));

        std::fs::remove_file(dir.path().join(MISSES_FILE)).unwrap();
        assert_eq!(left(minutes(1)), minutes(34));
        assert_eq!(waits(fresh.path(), &store, RIGHT, minutes(1)), minutes(34));
    }

    #[test]
    fn a_try_that_could_not_be_checked_is_not_counted() {
        let (dir, store, _) = locked();
        store
            .locked
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            open(dir.path(), &[&store], "wrong-1", HOURS(1)),
            Err(PasscodeError::Key(ProfileKeyError::KeystoreUnavailable(_)))
        ));
        store
            .locked
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(waiting(dir.path(), &[&store], HOURS(1)).unwrap().0, 0);
    }

    #[test]
    fn an_identity_opens_it_during_a_wait_and_takes_the_passcode_away() {
        let (dir, store, key) = locked();
        add_identity(dir.path(), &key, "aa", &[5; 64]).unwrap();
        for count in 1..=3 {
            miss(dir.path(), &store, &format!("wrong-{count}"), HOURS(1));
        }
        let opened = recover(dir.path(), "aa", &[5; 64], &store).unwrap();
        assert_eq!(*opened.0, *key.0);
        assert!(!is_set(dir.path()).unwrap());
        set(dir.path(), &key, RIGHT, &store).unwrap();
        open(dir.path(), &[&store], RIGHT, HOURS(1)).unwrap();
    }

    #[test]
    fn a_restored_phone_asks_for_the_passcode_when_its_secret_came_along() {
        let cloud = std::sync::Arc::new(Cloud::default());
        let (old, old_phone) = (tempfile::tempdir().unwrap(), cloud.device());
        let key = create(old.path(), &old_phone).unwrap();
        set_synced(old.path(), &old_phone, true).unwrap();
        set(old.path(), &key, RIGHT, &old_phone).unwrap();
        assert_eq!(cloud.len(), 1);

        let (new, new_phone) = (backed_up(old.path()), cloud.device());
        assert_eq!(miss(new.path(), &new_phone, "wrong-1", HOURS(1)).0, 1);
        for _ in 0..2 {
            let opened = open(new.path(), &[&new_phone], RIGHT, HOURS(1)).unwrap();
            assert_eq!(*opened.0, *key.0);
            assert_eq!(cloud.len(), 2);
        }

        let (brought, third) = (backed_up(old.path()), Memory::default());
        let name = load_existing(old.path()).unwrap().profile;
        std::fs::write(
            brought.path().join(RESTORED_SECRET),
            &*old_phone.read(&name).unwrap(),
        )
        .unwrap();
        open(brought.path(), &[&third], RIGHT, HOURS(1)).unwrap();
        assert!(!brought.path().join(RESTORED_SECRET).exists());
    }

    #[test]
    fn a_typed_passcode_lasts_until_the_device_restarts() {
        let (dir, store, key) = locked();
        let path = dir.path();
        assert!(opened(path, &[&store], b"boot 1").unwrap().is_none());
        for was in [true, false] {
            keep_opened(path, &key, was, &[&store], b"boot 1").unwrap();
            let (kept, locked) = opened(path, &[&store], b"boot 1").unwrap().unwrap();
            assert_eq!((*kept.0, locked), (*key.0, was));
        }
        // Nothing to a new passcode's secret or to another boot.
        set(path, &key, "another-1", &store).unwrap();
        assert!(opened(path, &[&store], b"boot 1").unwrap().is_none());
        keep_opened(path, &key, false, &[&store], b"boot 1").unwrap();
        assert!(opened(path, &[&store], b"boot 2").unwrap().is_none());
        assert!(!path.join(OPENED_FILE).exists());

        keep_opened(path, &key, false, &[&store], b"boot 2").unwrap();
        remove(path, &key, &store).unwrap();
        assert!(!path.join(OPENED_FILE).exists());
        keep_opened(path, &key, false, &[&store], b"boot 2").unwrap();
        assert!(!path.join(OPENED_FILE).exists());
    }

    #[test]
    fn a_deleted_profile_leaves_no_count_behind() {
        let (dir, store, _) = locked();
        miss(dir.path(), &store, "wrong-1", HOURS(1));
        discard(dir.path(), &store).unwrap();
        assert!(store.secrets.lock().unwrap().is_empty());
    }

    #[test]
    fn a_passcode_is_six_characters_and_not_an_obvious_one() {
        for short in ["", "12345", "ab cd"] {
            assert!(matches!(acceptable(short), Err(PasscodeError::TooShort)));
        }
        for common in [
            "123456", "654321", "000000", "121212", "123123", "112233", "Password", "abcdef",
        ] {
            assert!(
                matches!(acceptable(common), Err(PasscodeError::TooCommon)),
                "{common}"
            );
        }
        for fine in ["190274", "tidal-88", "\u{e9}t\u{e9} \u{e0} la mer"] {
            acceptable(fine).unwrap();
        }
    }
}
