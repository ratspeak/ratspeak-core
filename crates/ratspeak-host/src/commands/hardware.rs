//! Hardware (YubiKey/Nitrokey PIV) identity commands — thin wrappers over
//! `ratspeak_runtime::hardware`. Card I/O is blocking, so each runs on a
//! blocking task. Only compiled with the `hardware` feature.

use std::sync::Arc;

use crate::State;
use ratspeak_api::identity::{
    HardwareActivation, HardwareIdentity, HardwareIdentityRemoved, SecurityKeyDetection,
    UnlockFailure,
};
use ratspeak_api::{Ack, Secret};

use super::identity::{acquire_identity_mutation, run_identity_mutation};
use crate::db;
use crate::error::{AppError, AppResult};
use crate::helpers::{sanitize_announced_display_name, validate_hex};
use crate::state::{AppState, OwnedIdentitySwitchGuard};

fn check_piv_code(label: &str, value: &str) -> AppResult<()> {
    if value.len() < 6 || value.len() > 8 {
        return Err(AppError::bad_request(format!(
            "{label} must be 6-8 characters"
        )));
    }
    Ok(())
}

fn check_pin(pin: &str) -> AppResult<()> {
    check_piv_code("PIN", pin)
}

fn clean_nickname(nickname: &str) -> AppResult<String> {
    sanitize_announced_display_name(nickname).map_err(AppError::bad_request)
}

fn activity_reset_failed(
    operation: &'static str,
    _: ratspeak_runtime::activity::ActivityRecorderError,
) -> AppError {
    tracing::error!(
        operation,
        reason = "activity_reset_failed",
        "hardware operation aborted before state mutation"
    );
    AppError::new(
        "activity_reset_failed",
        "Could not confirm the Activity privacy reset; no hardware identity changes were made.",
    )
}

async fn shutdown_for_hardware_change(
    state: &Arc<AppState>,
    operation: &'static str,
) -> AppResult<()> {
    crate::shutdown_rns_lxmf(state)
        .await
        .map_err(|error| activity_reset_failed(operation, error))
}

/// The refusable first step of a hardware change's shutdown.
async fn reset_for_hardware_change(
    state: &AppState,
    operation: &'static str,
) -> AppResult<ratspeak_runtime::ActivityReset> {
    ratspeak_runtime::reset_activity_for_shutdown(state)
        .await
        .map_err(|error| activity_reset_failed(operation, error))
}

/// The live or locked hardware identity the inserted token backs, if any.
fn identity_backed_by_inserted_token(state: &AppState, inserted_serial: u32) -> Option<String> {
    let data_dir = &state.config.data_dir;
    let backed = |hash: &String| {
        ratspeak_runtime::hardware::registered_device_serial(data_dir, hash)
            .is_none_or(|serial| serial == inserted_serial)
    };
    let loaded_hardware = state.lxmf.lock().ok().and_then(|lxmf| {
        lxmf.as_ref()
            .filter(|manager| manager.is_hardware)
            .map(|manager| manager.identity_hash.clone())
    });
    loaded_hardware.filter(backed).or_else(|| {
        state.hw_locked_hash().filter(|hash| {
            data_dir
                .join("identities")
                .join(hash)
                .join("identity.hwid")
                .exists()
                && backed(hash)
        })
    })
}

/// Resolve and pin the inserted token while the caller holds
/// `identity_switch_lock`. A matching live/locked hardware identity is fully
/// reset and shut down before this returns, and its hash comes back.
async fn prepare_destructive_hardware_operation(
    state: &Arc<AppState>,
    operation: &'static str,
    overwrite_authorized: bool,
    identity_lifecycle: &Arc<OwnedIdentitySwitchGuard>,
) -> AppResult<(u32, Option<String>)> {
    let data_dir = state.config.data_dir.clone();
    let detected = run_identity_mutation(Arc::clone(identity_lifecycle), move || {
        ratspeak_runtime::hardware::detect(&data_dir)
    })
    .await
    .map_err(|_| AppError::internal("security key detection task panicked"))?;
    if !detected.detected {
        return Err(AppError::bad_request(
            ratspeak_runtime::hardware::NOT_DETECTED,
        ));
    }
    let expected_serial = detected.serial.ok_or_else(|| {
        AppError::conflict(
            "Could not verify the inserted security key; hardware operation was cancelled.",
        )
    })?;
    let shut_down = identity_backed_by_inserted_token(state, expected_serial);
    if shut_down.is_some() {
        if !overwrite_authorized {
            return Err(AppError::conflict(
                "This security key backs the active hardware identity. Confirm overwrite before replacing its keys.",
            ));
        }
        shutdown_for_hardware_change(state, operation).await?;
    }
    Ok((expected_serial, shut_down))
}

/// The identity a hardware change shut down stays locked, whatever the
/// change did to its token: its data and setup open again only through an
/// unlock, or once another identity is chosen. Its auto-lock went with the
/// shutdown.
fn keep_hardware_identity_locked(state: &AppState, hash: &str) {
    state.release_retained_identity_except("");
    state.clear_pending_hw_pin();
    state.disarm_auto_lock();
    state.set_hw_last_error(None);
    state.set_hw_locked(Some(hash.to_owned()));
    state.set_startup_stage("hw_locked");
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::DetectSecurityKey)]
pub async fn hw_detect(state: State<'_, Arc<AppState>>) -> AppResult<SecurityKeyDetection> {
    let data_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || ratspeak_runtime::hardware::detect(&data_dir))
        .await
        .map_err(|_| AppError::internal("hw detect task panicked"))
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ProvisionRecoverable)]
pub async fn hw_provision_recoverable(
    state: State<'_, Arc<AppState>>,
    pin: Secret,
    current_pin: Option<Secret>,
    nickname: String,
    force: bool,
) -> AppResult<HardwareIdentity> {
    check_pin(pin.expose())?;
    if let Some(current_pin) = &current_pin {
        check_pin(current_pin.expose())?;
    }
    let nickname = clean_nickname(&nickname)?;
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let (expected_serial, shut_down) = prepare_destructive_hardware_operation(
        &state,
        "hardware_provision_recoverable",
        force,
        &identity_lifecycle,
    )
    .await?;
    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let res = run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::provision_recoverable(
            &data_dir,
            &db,
            ratspeak_runtime::hardware::PinnedProvisionRequest {
                expected_serial,
                pin: pin.expose(),
                current_pin: current_pin.as_ref().map(Secret::expose),
                nickname: &nickname,
                force,
            },
        )
    })
    .await;
    if let Some(hash) = shut_down.as_deref() {
        keep_hardware_identity_locked(&state, hash);
    }
    let res = res
        .map_err(|_| AppError::internal("provision task panicked"))?
        .map_err(AppError::bad_request)?;
    Ok(res)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ProvisionHardwareOnly)]
pub async fn hw_provision_hardware_only(
    state: State<'_, Arc<AppState>>,
    pin: Secret,
    current_pin: Option<Secret>,
    nickname: String,
    force: bool,
) -> AppResult<HardwareIdentity> {
    check_pin(pin.expose())?;
    if let Some(current_pin) = &current_pin {
        check_pin(current_pin.expose())?;
    }
    let nickname = clean_nickname(&nickname)?;
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let (expected_serial, shut_down) = prepare_destructive_hardware_operation(
        &state,
        "hardware_provision_hardware_only",
        force,
        &identity_lifecycle,
    )
    .await?;
    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let res = run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::provision_hardware_only(
            &data_dir,
            &db,
            ratspeak_runtime::hardware::PinnedProvisionRequest {
                expected_serial,
                pin: pin.expose(),
                current_pin: current_pin.as_ref().map(Secret::expose),
                nickname: &nickname,
                force,
            },
        )
    })
    .await;
    if let Some(hash) = shut_down.as_deref() {
        keep_hardware_identity_locked(&state, hash);
    }
    let res = res
        .map_err(|_| AppError::internal("provision task panicked"))?
        .map_err(AppError::bad_request)?;
    Ok(res)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ImportSecurityKey)]
pub async fn hw_import_existing(
    state: State<'_, Arc<AppState>>,
    nickname: String,
) -> AppResult<HardwareIdentity> {
    let nickname = clean_nickname(&nickname)?;
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let res = run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::import_existing(&data_dir, &db, &nickname)
    })
    .await
    .map_err(|_| AppError::internal("import task panicked"))?
    .map_err(AppError::bad_request)?;
    Ok(res)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::RestoreToSecurityKey)]
pub async fn hw_restore(
    state: State<'_, Arc<AppState>>,
    phrase: Secret,
    pin: Secret,
    current_pin: Option<Secret>,
    nickname: String,
    force: bool,
) -> AppResult<HardwareIdentity> {
    check_pin(pin.expose())?;
    if let Some(current_pin) = &current_pin {
        check_pin(current_pin.expose())?;
    }
    let nickname = clean_nickname(&nickname)?;
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let (expected_serial, shut_down) = prepare_destructive_hardware_operation(
        &state,
        "hardware_restore",
        force,
        &identity_lifecycle,
    )
    .await?;
    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let res = run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::restore(
            &data_dir,
            &db,
            phrase.expose(),
            ratspeak_runtime::hardware::PinnedProvisionRequest {
                expected_serial,
                pin: pin.expose(),
                current_pin: current_pin.as_ref().map(Secret::expose),
                nickname: &nickname,
                force,
            },
        )
    })
    .await;
    if let Some(hash) = shut_down.as_deref() {
        keep_hardware_identity_locked(&state, hash);
    }
    let res = res
        .map_err(|_| AppError::internal("restore task panicked"))?
        .map_err(AppError::bad_request)?;
    Ok(res)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ResetSecurityKey)]
pub async fn hw_reset_piv(state: State<'_, Arc<AppState>>) -> AppResult<Ack> {
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let (expected_serial, shut_down) =
        prepare_destructive_hardware_operation(&state, "piv_reset", true, &identity_lifecycle)
            .await?;

    let reset = run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::reset_piv_application(expected_serial)
    })
    .await;
    if let Some(hash) = shut_down.as_deref() {
        keep_hardware_identity_locked(&state, hash);
    }
    reset
        .map_err(|_| AppError::internal("reset PIV task panicked"))?
        .map_err(AppError::bad_request)?;
    Ok(Ack { ok: true })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ChangeSecurityKeyPin)]
pub async fn hw_change_pin(
    state: State<'_, Arc<AppState>>,
    hash: String,
    current_pin: Secret,
    new_pin: Secret,
) -> AppResult<Ack> {
    if !validate_hex(&hash, 16, 128) {
        return Err(AppError::bad_request("Invalid hash"));
    }
    check_piv_code("Current PIN", current_pin.expose())?;
    check_piv_code("New PIN", new_pin.expose())?;
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let data_dir = state.config.data_dir.clone();
    run_identity_mutation(Arc::clone(&identity_lifecycle), move || {
        ratspeak_runtime::hardware::change_pin(
            &data_dir,
            &hash,
            current_pin.expose(),
            new_pin.expose(),
        )
    })
    .await
    .map_err(|_| AppError::internal("change PIN task panicked"))?
    .map_err(AppError::bad_request)?;
    Ok(Ack { ok: true })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::identity::RemoveHardwareIdentity)]
pub async fn hw_remove(
    state: State<'_, Arc<AppState>>,
    hash: String,
) -> AppResult<HardwareIdentityRemoved> {
    if !validate_hex(&hash, 16, 128) {
        return Err(AppError::bad_request("Invalid hash"));
    }
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;
    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let hash_for_remove = hash.clone();
    let remaining = super::identity::remove_identity_held(
        &state,
        &hash,
        &identity_lifecycle,
        |error| activity_reset_failed("hardware_identity_remove", error),
        move || {
            ratspeak_runtime::hardware::remove(&data_dir, &db, &hash_for_remove).map_err(|_| {
                tracing::error!(reason = "remove_failed", "hardware identity removal failed");
                AppError::internal("Could not remove hardware identity.")
            })
        },
    )
    .await?;
    Ok(HardwareIdentityRemoved {
        removed: true,
        needs_setup: remaining == 0,
    })
}

/// Activate this exact hardware identity, unlock it with the provided PIN, and
/// report success only if that identity is what the runtime loaded.
#[ratspeak_host_macros::command(contract = ratspeak_api::identity::ActivateHardwareIdentity)]
pub async fn hw_activate_and_unlock(
    state: State<'_, Arc<AppState>>,
    hash: String,
    pin: Secret,
) -> AppResult<HardwareActivation> {
    if !validate_hex(&hash, 16, 128) {
        return Err(AppError::bad_request("Invalid hash"));
    }
    check_pin(pin.expose())?;
    let state = Arc::clone(&state);
    let request_fence = state.activity_request_fence();
    let identity_lifecycle = acquire_identity_mutation(&state, request_fence).await?;

    let hash_for_lookup = hash.clone();
    let exists = db::spawn_db_with_lease(
        state.db.clone(),
        Arc::clone(&identity_lifecycle),
        move |p| db::get_identity(&p, &hash_for_lookup).is_some(),
    )
    .await
    .map_err(|_| AppError::internal("identity lookup db task panicked"))?;
    if !exists {
        return Err(AppError::not_found("Identity not found"));
    }

    let id_dir = state.config.data_dir.join("identities").join(&hash);
    if !id_dir.join("identity.hwid").exists() {
        return Err(AppError::bad_request(
            "Identity is not a hardware key identity",
        ));
    }

    // Without the previous identity a failed activation could not restore it.
    let previous_active =
        db::spawn_db_with_lease(state.db.clone(), Arc::clone(&identity_lifecycle), |p| {
            db::get_active_identity(&p)
        })
        .await
        .map_err(|_| AppError::internal("active identity db task panicked"))?
        .map_err(AppError::database_unavailable)?
        .map(|row| row.hash);
    // Every activation starts a new identity session; late work from the
    // previous one is fenced out before the runtime goes down.
    let reset = reset_for_hardware_change(&state, "hardware_identity_activate").await?;
    state.bump_identity_session_generation();
    crate::finish_shutdown(&state, &reset).await;

    let hash_for_active = hash.clone();
    let activation = db::spawn_db_with_lease(
        state.db.clone(),
        Arc::clone(&identity_lifecycle),
        move |p| db::set_active_identity(&p, &hash_for_active),
    )
    .await;
    if !matches!(activation, Ok(Ok(()))) {
        tracing::error!(
            reason = "activate_failed",
            "hardware identity activation failed"
        );
        let error = AppError::internal("Could not activate hardware identity.");
        // The runtime is down: bring the previous identity back, in a session
        // of its own, and end the switch as a failed one does.
        state.bump_identity_session_generation();
        super::identity::resume_previous(&state, previous_active, &hash).await;
        super::identity::emit_switch_failed(&state, &hash, &error.message);
        return Err(error);
    }

    state.clear_identity_scoped_runtime_state();
    // No way back to the previous identity from here: its unlock goes.
    state.release_retained_identity_except(&hash);
    state.set_hw_last_error(None);
    // Locked until the load has checked the PIN.
    state.set_hw_locked(Some(hash.clone()));
    state.stage_pending_hw_pin(&hash, pin);
    if let Ok(mut sig) = state.session_shutdown.write() {
        *sig = rns_runtime::lifecycle::ShutdownSignal::new();
    }
    state.set_startup_stage("checking");
    crate::init_rns_lxmf(Arc::clone(&state), state.config.data_root.clone()).await;
    crate::commands::ble::restore_ble_peer_if_requested(Arc::clone(&state)).await;

    let loaded_identity = state
        .lxmf
        .lock()
        .ok()
        .and_then(|lxmf| lxmf.as_ref().map(|mgr| mgr.identity_hash.clone()));
    if loaded_identity.as_deref() == Some(hash.as_str()) {
        state.set_hw_locked(None);
        state.set_hw_last_error(None);
        return Ok(HardwareActivation {
            ok: true,
            hash,
            failure: None,
        });
    }

    let msg = state
        .take_hw_last_error()
        .unwrap_or_else(|| match loaded_identity {
            Some(other) => format!("Hardware unlock loaded a different identity ({other})."),
            None => "Could not unlock the hardware identity.".to_string(),
        });
    state.set_hw_locked(Some(hash.clone()));
    state.set_startup_stage("hw_locked");
    let locked = msg.contains("PIN locked");
    Ok(HardwareActivation {
        ok: false,
        hash,
        failure: Some(UnlockFailure {
            remaining: parse_remaining(&msg),
            error: msg,
            locked,
            misses: None,
            wait_secs: None,
        }),
    })
}

/// Pull N from RatkeyError::PinFailed's "(N attempts remaining)" Display.
fn parse_remaining(msg: &str) -> Option<u8> {
    let idx = msg.find(" attempts remaining")?;
    msg[..idx]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A hardware change that shut down the identity its token backs keeps
    // that identity locked: its data opens again only through an unlock.
    #[test]
    fn a_hardware_change_keeps_the_identity_it_shut_down_locked() {
        let root = tempfile::tempdir().unwrap();
        crate::lxmf::initialize_storage_namespace(root.path()).unwrap();
        let config = crate::config::DashboardConfig::new(root.path().into());
        let pool = db::init_pool(root.path()).unwrap();
        db::init_schema(&pool).unwrap();
        let state = AppState::new(config, pool, Arc::new(ratspeak_common::NoopEmitter));
        let hash = "cc".repeat(16);
        state.stage_pending_hw_pin(&hash, Secret::new("123456"));
        state.set_hw_last_error(Some("PIN incorrect".into()));
        state.arm_auto_lock(
            &hash,
            ratspeak_api::identity::LockKind::Hardware,
            std::time::Duration::from_secs(60),
            false,
        );

        keep_hardware_identity_locked(&state, &hash);

        assert_eq!(state.hw_locked_hash().as_deref(), Some(hash.as_str()));
        assert_eq!(state.get_startup_stage(), "hw_locked");
        assert!(
            state.take_pending_hw_pin().is_none(),
            "its PIN outlived the change"
        );
        assert!(state.take_hw_last_error().is_none());
        assert!(state.auto_lock.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hardware_mutation_cancelled_waiter_keeps_actual_disk_worker_owned() {
        let root = tempfile::tempdir().unwrap();
        crate::lxmf::initialize_storage_namespace(root.path()).unwrap();
        let config = crate::config::DashboardConfig::new(root.path().into());
        let pool = db::init_pool(root.path()).unwrap();
        db::init_schema(&pool).unwrap();
        let state = Arc::new(AppState::new(
            config,
            pool,
            Arc::new(ratspeak_common::NoopEmitter),
        ));
        let lease = acquire_identity_mutation(&state, state.activity_request_fence())
            .await
            .unwrap();
        let worker_lease = Arc::clone(&lease);
        let artifact = state
            .config
            .data_dir
            .join("identities/fake-hardware-registration");
        let worker_artifact = artifact.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        // The same production worker wrapper stands in for PCSC/device writes.
        let waiter = tokio::spawn(async move {
            run_identity_mutation(worker_lease, move || {
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                std::fs::write(worker_artifact, b"device registration finished").unwrap();
            })
            .await
        });
        ready_rx.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        drop(lease);
        let reset_state = Arc::clone(&state);
        let mut reset = tokio::spawn(async move {
            let _lifecycle = reset_state.identity_switch_lock.lock_owned().await;
            crate::lxmf::clear_identity_storage_namespace(&reset_state.config.data_dir).unwrap();
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(40), &mut reset)
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), reset)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !artifact.exists(),
            "a cancelled hardware waiter must not recreate files after reset"
        );
    }
}
