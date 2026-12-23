//! The app's one passcode, and unlocking with it.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ratspeak_api::app_lock::{AppLock, LOCK_MINUTES, LockChallenge};
use ratspeak_api::identity::{LockKind, SetPasscodeArgs, UnlockFailure, UnlockOutcome};
use ratspeak_api::{Ack, Secret};
use ratspeak_runtime::vault::opened;
use ratspeak_runtime::vault::profile_key::passcode::{
    self, PasscodeError, wait_refusal, wrong_words,
};

use super::identity::{pin_refusal, protected_identity_kind};
use crate::error::{AppError, AppResult};
use crate::recovery::RecoverError;
use crate::state::AppState;
use crate::{State, vault};

/// What a locked app still answers: what draws the lock, opens it, and
/// handles a call.
const WHILE_LOCKED: &[&str] = &[
    "api_app_lock",
    "app_in_use",
    "app_lock_challenge",
    "lock_app",
    "recover_app_lock",
    "unlock_app",
    "unlock_identity",
    "api_startup_progress",
    "api_version",
    "get_network_migration_status",
    // The page's colours and size, which the lock is drawn in.
    "api_app_settings",
    // Ratspeak composes its alerts with these; a locked one says least.
    "api_notification_settings",
    "request_app_route",
    "voice_answer",
    "voice_hangup",
    "voice_microphone_access",
    "voice_reject",
    "voice_restart_speaker",
    "voice_set_microphone_muted",
    "voice_status",
];

/// Why a locked app refuses `name`.
pub(crate) fn refusal(state: &AppState, name: &str) -> Option<AppError> {
    (!WHILE_LOCKED.contains(&name) && state.app_locked())
        .then(|| AppError::new(ratspeak_ipc::codes::LOCKED, "Unlock Ratspeak first."))
}

pub(crate) fn refused(error: PasscodeError) -> AppError {
    match error {
        // What every page since 2.0 knows a wrong one by.
        PasscodeError::Wrong { .. } | PasscodeError::Wait { .. } => {
            AppError::unauthorized(error.words())
        }
        error => AppError::new(error.reason(), error.words()),
    }
}

/// Run `work` on the profile's key, one passcode check at a time.
async fn with_key<T: Send + 'static>(
    state: &Arc<AppState>,
    work: impl FnOnce(&std::path::Path, &vault::VaultJob) -> Result<T, PasscodeError> + Send + 'static,
) -> Result<T, PasscodeError> {
    let app_dir = state.config.data_dir.clone();
    let job = vault::try_acquire_job().map_err(PasscodeError::Unchecked)?;
    tokio::task::spawn_blocking(move || work(&app_dir, &job))
        .await
        .map_err(|_| PasscodeError::Unchecked(vault::VaultError::Kdf("the check stopped".into())))?
}

async fn lock_info(state: &Arc<AppState>) -> AppResult<AppLock> {
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        let locked = state.app_locked();
        let passcode = state.app_has_passcode();
        let app_dir = &state.config.data_dir;
        let (misses, wait) = if passcode {
            opened::passcode_wait(app_dir).map_err(refused)?
        } else {
            (0, Duration::ZERO)
        };
        Ok(AppLock {
            passcode,
            digits: opened::passcode_is_digits(app_dir).unwrap_or_default(),
            locked,
            minutes: state.app_lock_minutes(),
            misses,
            wait_secs: wait.as_secs(),
            available: matches!(opened::key(app_dir), Ok(Some(_))),
            ended: !passcode && state.app_passcode_ended(),
            biometrics: passcode && state.app_lock_biometrics(),
            biometrics_ready: locked && state.app_lock_takes_a_key(),
        })
    })
    .await
    .map_err(|_| AppError::internal("app lock task panicked"))?
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::GetAppLock)]
pub async fn api_app_lock(state: State<'_, Arc<AppState>>) -> AppResult<AppLock> {
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::SetAppPasscode)]
pub async fn set_app_passcode(
    state: State<'_, Arc<AppState>>,
    passcode: Secret,
    current: Option<Secret>,
) -> AppResult<AppLock> {
    let has = state.app_has_passcode();
    with_key(&state, move |app_dir, job| {
        passcode::acceptable(passcode.expose())?;
        opened::stretch_for_pins(app_dir, passcode.expose())?;
        if has {
            let current = current.as_ref().map_or("", Secret::expose);
            opened::unlock(app_dir, current)?;
        }
        opened::set_passcode(app_dir, passcode.expose())?;
        opened::fold_same_pins(app_dir, passcode.expose(), job);
        Ok(())
    })
    .await
    .map_err(refused)?;
    state.app_opened(true);
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::RemoveAppPasscode)]
pub async fn remove_app_passcode(
    state: State<'_, Arc<AppState>>,
    current: Secret,
) -> AppResult<AppLock> {
    remove(&state, current).await?;
    lock_info(&state).await
}

pub(crate) async fn remove(state: &Arc<AppState>, current: Secret) -> AppResult<Ack> {
    with_key(state, move |app_dir, _| {
        opened::unlock(app_dir, current.expose())?;
        Ok(opened::remove_passcode(app_dir)?)
    })
    .await
    .map_err(refused)?;
    state.app_opened(false);
    Ok(Ack { ok: true })
}

/// Whether the profile is encrypted, so it can have a passcode.
pub(crate) async fn available(state: &Arc<AppState>) -> bool {
    let app_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || matches!(opened::key(&app_dir), Ok(Some(_))))
        .await
        .unwrap_or(false)
}

/// `set_identity_passcode` where the app has the one passcode. `current` is
/// that, or the PIN the identity still has of its own.
pub(crate) async fn set_from_identity(
    state: &Arc<AppState>,
    args: SetPasscodeArgs,
) -> AppResult<Ack> {
    let has = state.app_has_passcode();
    let own_pin = protected_identity_kind(state, &args.hash) == Some(LockKind::Passcode);
    let _identity = state.identity_switch_lock.lock_routine().await;
    with_key(state, move |app_dir, job| {
        let chosen = args.passcode.expose();
        let current = args.current.as_ref().map_or("", Secret::expose);
        passcode::acceptable(chosen)?;
        opened::stretch_for_pins(app_dir, chosen)?;
        if own_pin {
            opened::fold_pin(app_dir, &args.hash, current, job)?;
        } else if has {
            opened::unlock(app_dir, current)?;
        }
        opened::set_passcode(app_dir, chosen)?;
        opened::fold_same_pins(app_dir, chosen, job);
        Ok(())
    })
    .await
    .map_err(|error| match error {
        PasscodeError::Unchecked(error) => pin_refusal(error),
        error => refused(error),
    })?;
    state.app_opened(true);
    Ok(Ack { ok: true })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::SetAppLockMinutes)]
pub async fn set_app_lock_minutes(
    state: State<'_, Arc<AppState>>,
    minutes: Option<u32>,
) -> AppResult<AppLock> {
    if minutes.is_some_and(|minutes| !LOCK_MINUTES.contains(&minutes)) {
        return Err(AppError::bad_request("Not one of the times to lock after"));
    }
    let worker = Arc::clone(&state);
    tokio::task::spawn_blocking(move || worker.set_app_lock_minutes(minutes))
        .await
        .map_err(|_| AppError::internal("app lock time task panicked"))?
        .map_err(AppError::internal)?;
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::LockApp)]
pub async fn lock_app(state: State<'_, Arc<AppState>>) -> AppResult<AppLock> {
    state.lock_app();
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::AppInUse)]
pub async fn app_in_use(state: State<'_, Arc<AppState>>) -> AppResult<Ack> {
    state.app_in_use();
    Ok(Ack { ok: true })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::SetAppLockBiometrics)]
pub async fn set_app_lock_biometrics(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> AppResult<AppLock> {
    if enabled && !state.app_has_passcode() {
        return Err(AppError::bad_request("Set a passcode first"));
    }
    state.set_app_lock_biometrics(enabled);
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::AddAppLockKey)]
pub async fn add_app_lock_key(state: State<'_, Arc<AppState>>, key: String) -> AppResult<AppLock> {
    // An uncompressed P-256 point.
    let point = BASE64.decode(&key).unwrap_or_default();
    if point.len() != 65 || point[0] != 4 {
        return Err(AppError::bad_request("Not a P-256 public key"));
    }
    if !state.add_app_lock_key(key) {
        return Err(AppError::bad_request("Biometrics are off"));
    }
    lock_info(&state).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::AppLockChallenge)]
pub async fn app_lock_challenge(state: State<'_, Arc<AppState>>) -> AppResult<LockChallenge> {
    Ok(LockChallenge {
        challenge: BASE64.encode(state.app_lock_challenge()),
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::UnlockApp)]
pub async fn unlock_app(
    state: State<'_, Arc<AppState>>,
    key: String,
    signature: String,
) -> AppResult<AppLock> {
    let worker = Arc::clone(&state);
    let opened = tokio::task::spawn_blocking(move || {
        let opened =
            worker.open_app_lock_with(&key, |challenge| signed(&key, &signature, challenge));
        // A host that restarts finds it open too.
        opened.then(|| opened::set_left(&worker.config.data_dir, opened::Left::Open))
    })
    .await
    .map_err(|_| AppError::internal("app unlock task panicked"))?;
    match opened {
        None => Err(AppError::unauthorized("Enter your passcode.")),
        Some(kept) => {
            if let Err(error) = kept {
                tracing::warn!(
                    reason = "lock_not_kept",
                    kind = error.kind(),
                    "a host that restarts now is locked"
                );
            }
            lock_info(&state).await
        }
    }
}

/// Whether `key` signed `challenge`, both as an app sends them.
fn signed(key: &str, signature: &str, challenge: &[u8; 32]) -> bool {
    let (Ok(point), Ok(signature)) = (BASE64.decode(key), BASE64.decode(signature)) else {
        return false;
    };
    let proof = [ratspeak_common::APP_LOCK_PROOF, challenge].concat();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, point)
        .verify(&proof, &signature)
        .is_ok()
}

#[ratspeak_host_macros::command(contract = ratspeak_api::app_lock::RecoverAppLock)]
pub async fn recover_app_lock(
    state: State<'_, Arc<AppState>>,
    secret: Secret,
    pin: Option<Secret>,
) -> AppResult<AppLock> {
    let app_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        crate::recovery::end_passcode(&app_dir, secret.expose(), pin.as_ref().map(Secret::expose))
    })
    .await
    .map_err(|_| AppError::internal("app lock recovery task panicked"))?
    .map_err(|error| {
        AppError::new(
            error.reason(),
            match error {
                RecoverError::NotAKey => "That isn't a recovery phrase or an identity's key",
                RecoverError::BackupPin => "That PIN doesn't open this backup",
                RecoverError::NoSuchIdentity => "No identity here has this phrase or key",
                RecoverError::KeystoreUnavailable => "This device's keystore didn't answer",
                RecoverError::Busy | RecoverError::Failed => "This data couldn't be opened",
            },
        )
    })?;
    state.set_app_passcode_ended(true);
    state.app_opened(false);
    lock_info(&state).await
}

/// `unlock_identity` for a locked app.
pub(crate) async fn unlock(state: &Arc<AppState>, typed: Secret) -> AppResult<UnlockOutcome> {
    let failed = |error, misses: u32, wait: Duration| {
        Ok(UnlockOutcome {
            ok: false,
            kind: LockKind::Passcode,
            failure: Some(UnlockFailure {
                error,
                locked: false,
                remaining: None,
                misses: Some(misses),
                wait_secs: Some(wait.as_secs()),
            }),
        })
    };
    match with_key(state, move |app_dir, _| {
        opened::unlock(app_dir, typed.expose())
    })
    .await
    {
        Ok(_) => {
            state.app_opened(true);
            Ok(UnlockOutcome {
                ok: true,
                kind: LockKind::Passcode,
                failure: None,
            })
        }
        Err(PasscodeError::Wrong { misses, wait }) => {
            failed(wrong_words("passcode", misses, wait), misses, wait)
        }
        Err(PasscodeError::Wait { misses, wait }) => {
            failed(wait_refusal("passcode", wait), misses, wait)
        }
        Err(error) => Err(refused(error)),
    }
}

/// Check the passcode of an unlocked app again before it shows a key.
pub(crate) async fn check(state: &Arc<AppState>, typed: Option<Secret>) -> AppResult<()> {
    let typed = typed.ok_or_else(|| AppError::unauthorized("Enter your passcode"))?;
    with_key(state, move |app_dir, _| {
        opened::unlock(app_dir, typed.expose())
    })
    .await
    .map(drop)
    .map_err(refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_key_over_this_challenge_opens_it() {
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pair = || {
            let pkcs8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap()
        };
        let (app, other) = (pair(), pair());
        let key = BASE64.encode(app.public_key().as_ref());
        let sign = |pair: &EcdsaKeyPair, message: &[u8]| {
            BASE64.encode(pair.sign(&rng, message).unwrap().as_ref())
        };
        let challenge = [7; 32];
        let proof = [ratspeak_common::APP_LOCK_PROOF, &challenge].concat();
        assert!(signed(&key, &sign(&app, &proof), &challenge));
        assert!(!signed(&key, &sign(&app, &proof), &[8; 32]));
        assert!(!signed(&key, &sign(&app, &challenge), &challenge));
        assert!(!signed(&key, &sign(&other, &proof), &challenge));
        assert!(!signed(&key, "", &challenge));
    }

    #[test]
    fn every_command_a_locked_app_answers_exists() {
        for name in WHILE_LOCKED {
            assert!(crate::registry::handler(name).is_some(), "{name}");
        }
    }
}
