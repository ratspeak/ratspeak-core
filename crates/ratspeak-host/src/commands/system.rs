//! System commands: version, startup, lifecycle, unread, restart/shutdown,
//! factory reset, clear-* ops.

use std::sync::Arc;

use crate::State;
use ratspeak_api::Notice;
use ratspeak_api::events;
use ratspeak_api::identity::IdentityReset;
use ratspeak_api::messaging::{IdentityDataCleared, UnreadCount};
use ratspeak_api::network::{AnnouncesCleared, PathsCleared};
use ratspeak_api::system::{
    AppRoute, AppRouteArgs, AppRouteDelivered, CreatedIdentity, DiagnosticBundle, DiagnosticLog,
    DiagnosticLogTail, ForegroundState, HostVersion, SetForegroundArgs, SetupCompleteArgs,
    SetupCreated, SetupIdentity, SetupOutcome, SetupStatus, StartupProgress, SystemStatus,
};
use ratspeak_common::EmitEvent;
use ratspeak_ipc::ClientKind;

use crate::commands::shared::{active_rns_config_dir, format_contacts_list};
use crate::db;
use crate::error::{AppError, AppResult};
use crate::helpers::{active_identity_id, sanitize_announced_display_name};
use crate::state::AppState;

fn reset_identity_storage_error(_: impl std::fmt::Display) -> AppError {
    tracing::error!(
        reason = "identity_reset_incomplete",
        "identity data reset could not finish"
    );
    AppError::internal(
        "Reset could not finish removing identity data. Restart the app and retry the reset.",
    )
}

fn storage_warning(data_dir: &std::path::Path) -> Option<&'static str> {
    use rns_identity::persistence::{StorageRisk, storage_risk};
    match storage_risk(data_dir).ok().flatten()? {
        StorageRisk::Volatile => Some(
            "Ratspeak's data is in temporary memory, so messages and keys are lost when this device restarts.",
        ),
        _ => Some(
            "Ratspeak's data is on a network or virtual drive, so recent messages and keys may not survive a crash or power loss.",
        ),
    }
}

fn profile_lock_warning(data_root: &std::path::Path) -> Option<&'static str> {
    ratspeak_runtime::owner_lock::unenforced(data_root).then_some(
        "This drive can't lock Ratspeak's data, so open it in only one Ratspeak Core, on one device, at a time.",
    )
}

const DIAGNOSTIC_LOG_SETTING: &str = "diagnostic_log";
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const DIAGNOSTIC_LOG_TAIL_BYTES: usize = 256 * 1024;

fn diagnostic_log() -> DiagnosticLog {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let available = ratspeak_diagnostics::file_log_directory().is_some();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let available = false;
    DiagnosticLog {
        enabled: ratspeak_diagnostics::file_log_enabled(),
        available,
    }
}

fn no_diagnostic_log() -> AppError {
    AppError::service_unavailable("This device keeps no diagnostic log")
}

async fn switch_diagnostic_log(enabled: bool) -> AppResult<()> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return tokio::task::spawn_blocking(move || ratspeak_diagnostics::set_file_log(enabled))
        .await
        .map_err(|_| AppError::internal("diagnostic log task panicked"))?
        .map_err(|_| AppError::internal("The diagnostic log could not be opened"));
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = enabled;
        Err(no_diagnostic_log())
    }
}

/// The diagnostic log is the user's choice; it resumes with the host.
pub(crate) async fn resume_diagnostic_log(pool: &db::DbPool) {
    let saved = db::spawn_db(pool.clone(), |p| {
        db::get_setting(&p, DIAGNOSTIC_LOG_SETTING)
    })
    .await
    .ok()
    .flatten();
    if saved.as_deref() == Some("true")
        && diagnostic_log().available
        && switch_diagnostic_log(true).await.is_err()
    {
        tracing::warn!(
            reason = "file_writer_unavailable",
            "diagnostic log did not resume"
        );
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetDiagnosticLog)]
pub async fn api_diagnostic_log() -> AppResult<DiagnosticLog> {
    Ok(diagnostic_log())
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::SetDiagnosticLog)]
pub async fn set_diagnostic_log(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> AppResult<DiagnosticLog> {
    if !diagnostic_log().available {
        return Err(no_diagnostic_log());
    }
    let previous = ratspeak_diagnostics::file_log_enabled();
    switch_diagnostic_log(enabled).await?;
    let saved = db::spawn_db(state.db.clone(), move |p| {
        db::try_set_setting(
            &p,
            DIAGNOSTIC_LOG_SETTING,
            if enabled { "true" } else { "false" },
        )
    })
    .await
    .map_err(|_| AppError::internal("diagnostic log db task panicked"))
    .and_then(|saved| saved.map_err(AppError::database_unavailable));
    if let Err(error) = saved {
        // The log stays as the saved choice has it.
        let _ = switch_diagnostic_log(previous).await;
        return Err(error);
    }
    let log = diagnostic_log();
    // Every Ratspeak process on this device follows the switch with its own log.
    state.emit::<events::DiagnosticLogUpdated>(&log);
    Ok(log)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetDiagnosticLogTail)]
pub async fn api_diagnostic_log_tail() -> AppResult<DiagnosticLogTail> {
    if !diagnostic_log().available {
        return Err(no_diagnostic_log());
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let text = tokio::task::spawn_blocking(|| {
        ratspeak_diagnostics::file_log_tail(DIAGNOSTIC_LOG_TAIL_BYTES)
    })
    .await
    .map_err(|_| AppError::internal("diagnostic log task panicked"))?
    .map_err(|_| AppError::internal("The diagnostic log could not be read"))?;
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let text = String::new();
    Ok(DiagnosticLogTail { text })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetDiagnosticBundle)]
pub async fn api_diagnostic_bundle() -> AppResult<DiagnosticBundle> {
    if !diagnostic_log().available {
        return Err(no_diagnostic_log());
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let parts = tokio::task::spawn_blocking(|| {
        ratspeak_diagnostics::file_log_tails(DIAGNOSTIC_LOG_TAIL_BYTES)
    })
    .await
    .map_err(|_| AppError::internal("diagnostic log task panicked"))?
    .map_err(|_| AppError::internal("The diagnostic logs could not be read"))?
    .into_iter()
    .map(|(process, text)| ratspeak_api::system::DiagnosticLogPart { process, text })
    .collect();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let parts = Vec::new();
    Ok(DiagnosticBundle { parts })
}

const APP_ROUTE_MAX: usize = 32;
const APP_ROUTE_ARG_MAX: usize = 256;

fn app_route(args: AppRouteArgs) -> AppResult<(ClientKind, AppRoute)> {
    let kind = crate::events::app_kind(&args.app)
        .ok_or_else(|| AppError::bad_request("app must be messenger or network_app"))?;
    let route = &args.route;
    if route.is_empty()
        || route.len() > APP_ROUTE_MAX
        || !route
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    {
        return Err(AppError::bad_request(
            "route must be 1 to 32 characters of a-z and _",
        ));
    }
    if args
        .arg
        .as_ref()
        .is_some_and(|arg| arg.len() > APP_ROUTE_ARG_MAX)
    {
        return Err(AppError::bad_request("arg is longer than 256 bytes"));
    }
    let arg = args
        .arg
        .map(|arg| arg.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|arg| !arg.is_empty());
    Ok((
        kind,
        AppRoute {
            app: args.app,
            route: args.route,
            arg,
        },
    ))
}

/// Routes UI, not data, so it needs no identity session and answers while locked.
#[ratspeak_host_macros::command(contract = ratspeak_api::system::RequestAppRoute)]
pub async fn request_app_route(
    state: State<'_, Arc<AppState>>,
    args: AppRouteArgs,
) -> AppResult<AppRouteDelivered> {
    let (kind, route) = app_route(args)?;
    let attached = match kind {
        ClientKind::Messenger => state.messenger_attached(),
        _ => state.network_app_attached(),
    };
    let emitted = state
        .emitter
        .try_emit_event::<events::AppRoute>(&route)
        .is_ok();
    Ok(AppRouteDelivered {
        delivered: attached && emitted,
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetVersion)]
pub async fn api_version() -> AppResult<HostVersion> {
    Ok(HostVersion {
        name: "Ratspeak Core".into(),
        reticulum: rns_runtime::constants::RETICULUM_COMPAT_VERSION.into(),
        lxmf: lxmf_core::constants::LXMF_COMPAT_VERSION.into(),
        version: ratspeak_common::display_version().into(),
    })
}

/// The settings key that records the "Ratspeak is now two apps" notice as seen.
pub const ADOPTION_NOTICE_SEEN: &str = "adoption_notice_seen";

/// `host_info`'s `adoption`: whether this profile was adopted from Ratspeak 1.x,
/// and whether its one-time notice is still to show.
pub fn adoption_info(state: &AppState) -> serde_json::Value {
    let Some(record) = crate::db::adoption::record(&state.config.data_root) else {
        return serde_json::json!({ "state": "none" });
    };
    let seen = db::get_setting(&state.db, ADOPTION_NOTICE_SEEN).is_some();
    serde_json::json!({
        "state": "done",
        "from_schema": record.from_schema,
        "at": record.at,
        "copy_until": record.copy.is_some().then_some(record.keep_until),
        "notice": !seen,
        "rebuilt": record.rebuilt,
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::SeeAdoptionNotice)]
pub async fn api_adoption_notice_seen(
    state: State<'_, Arc<AppState>>,
) -> AppResult<ratspeak_api::Ack> {
    let pool = state.db.clone();
    db::spawn_db(pool, |p| db::set_setting(&p, ADOPTION_NOTICE_SEEN, "1"))
        .await
        .map_err(|_| AppError::internal("settings write task failed"))?;
    Ok(ratspeak_api::Ack { ok: true })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetStartupProgress)]
pub async fn api_startup_progress(state: State<'_, Arc<AppState>>) -> AppResult<StartupProgress> {
    let mut stage = state.get_startup_stage();
    let mut locked = state.hw_locked_hash();
    let mut kind = None;
    if state.app_locked() {
        // What every page since 2.0 draws its lock from.
        return Ok(StartupProgress {
            stage: "hw_locked".into(),
            hw_locked: Some(crate::helpers::active_identity_id(&state)),
            hw_locked_kind: Some(ratspeak_api::identity::LockKind::Passcode),
            storage_warning: None,
            profile_lock_warning: None,
            rns_config_notice: None,
            stamp: state.announce_stamp_status(),
        });
    }
    if let Some(h) = locked.as_deref() {
        kind = crate::commands::identity::protected_identity_kind(&state, h);
        if kind.is_none() {
            // The locked identity was removed locally while the backend was
            // still alive. Do not surface a passcode prompt for an orphaned
            // hardware lock; clear it and let setup/status drive the UI.
            state.set_hw_locked(None);
            state.set_hw_last_error(None);
            locked = None;
            if stage == "hw_locked" {
                state.set_startup_stage("ready");
                stage = "ready".to_string();
            }
        }
    }
    Ok(StartupProgress {
        stage,
        hw_locked: locked,
        hw_locked_kind: kind,
        storage_warning: storage_warning(&state.config.data_dir).map(str::to_string),
        profile_lock_warning: profile_lock_warning(&state.config.data_root).map(str::to_string),
        rns_config_notice: state
            .legacy_rns_config_notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        stamp: state.announce_stamp_status(),
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetSetupStatus)]
pub async fn api_setup_status(state: State<'_, Arc<AppState>>) -> AppResult<SetupStatus> {
    let identities = db::spawn_db(state.db.clone(), |p| db::get_all_identities(&p))
        .await
        .unwrap_or_else(|_| {
            tracing::error!(reason = "task_panicked", "db task panicked");
            Default::default()
        });
    // Rows whose keys a backup left out wait for their phrases; setup still runs.
    let data_dir = &state.config.data_dir;
    Ok(SetupStatus {
        needs_setup: identities
            .iter()
            .all(|identity| ratspeak_runtime::identity_key_missing(data_dir, &identity.hash)),
    })
}

fn notice(message: &str) -> Notice {
    Notice {
        message: message.to_string(),
    }
}

fn setup_failed(error: impl Into<String>) -> SetupOutcome {
    SetupOutcome {
        ok: false,
        error: Some(error.into()),
        identity: None,
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::CompleteSetup)]
pub async fn api_setup_complete(
    state: State<'_, Arc<AppState>>,
    args: SetupCompleteArgs,
) -> AppResult<SetupOutcome> {
    let display_name = sanitize_announced_display_name(args.display_name.as_deref().unwrap_or(""))
        .map_err(AppError::bad_request)?;
    setup_identity(state.inner(), display_name, false).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::CreateFirstIdentity)]
pub async fn api_setup_create(
    state: State<'_, Arc<AppState>>,
    display_name: String,
) -> AppResult<SetupCreated> {
    let display_name =
        sanitize_announced_display_name(&display_name).map_err(AppError::bad_request)?;
    let outcome = setup_identity(state.inner(), display_name, true).await?;
    Ok(SetupCreated {
        ok: outcome.ok,
        error: outcome.error,
        identity: outcome.identity.map(|identity| CreatedIdentity {
            identity_hash: identity.identity_hash,
            lxmf_hash: identity.lxmf_hash,
            display_name: identity.display_name,
        }),
    })
}

/// Creates the first identity, or (`create_only` false) renames the active one.
async fn setup_identity(
    state: &Arc<AppState>,
    display_name: String,
    create_only: bool,
) -> AppResult<SetupOutcome> {
    let _identity_lifecycle = state.identity_switch_lock.lock().await;
    // The server's gate saw no lock; one may have landed while this waited.
    if state.hw_locked_hash().is_some() {
        return Err(AppError::new(
            ratspeak_ipc::codes::LOCKED,
            "Unlock this identity first.",
        ));
    }

    // Idempotent: api_setup_complete is called twice (create, then "Connect" with
    // a display name). Generate a recoverable (mnemonic-derived) identity only on
    // the FIRST call; later calls load the existing one and just update the name.
    // The mnemonic is returned on the first call and persisted with the same
    // at-rest protection as the identity key for later re-display.
    // A failed read is not "no identity": it would create a second one.
    let existing = db::spawn_db(state.db.clone(), |p| db::get_active_identity(&p))
        .await
        .map_err(|_| AppError::internal("setup identity read task failed"))?
        .map_err(AppError::database_unavailable)?;

    // One creation per profile: an identity that exists but is not in use
    // (switched away, or left inactive by an older build) is offered instead.
    if create_only && existing.is_none() {
        let saved = db::spawn_db(state.db.clone(), |p| db::identity_hashes_by_last_use(&p))
            .await
            .map_err(|_| AppError::internal("setup identity read task failed"))?
            .map_err(AppError::database_unavailable)?;
        let data_dir = &state.config.data_dir;
        if saved
            .iter()
            .any(|hash| !ratspeak_runtime::identity_key_missing(data_dir, hash))
        {
            return Err(AppError::conflict("An identity is already set up."));
        }
    }
    let (identity_hash, lxmf_hash, mnemonic) = if let Some(identity) = existing {
        if create_only {
            return Err(AppError::conflict("An identity is already set up."));
        }
        (identity.hash, identity.lxmf_hash, None)
    } else {
        // The phrase shown below is stored with the identity, or neither is.
        let job = ratspeak_runtime::vault::try_acquire_job()
            .map_err(|e| AppError::service_unavailable(e.to_string()))?;
        let (m, key) = match ratspeak_runtime::generate_recoverable_key() {
            Ok(v) => v,
            Err(e) => return Ok(setup_failed(e)),
        };
        let write_dir = state.config.data_dir.clone();
        let write_db = state.db.clone();
        let write_nick = display_name.clone();
        let write_phrase = m.clone();
        // The key comes back on the heap, never copied, for the stamp below.
        let (write, key) = tokio::task::spawn_blocking(move || {
            let write = crate::lxmf::LxmfManager::import_identity_with_phrase(
                &write_dir,
                &key,
                Some((write_phrase.expose(), &job)),
                &write_nick,
                &write_db,
            );
            (write, key)
        })
        .await
        .map_err(|_| AppError::internal("setup write task panicked"))?;
        let (hash, lxmf_hash) = match write {
            Ok(t) => t,
            Err(error @ crate::lxmf::IdentityImportError::Phrase(_)) => {
                return Err(super::identity::identity_import_error(error));
            }
            Err(e) => {
                return Ok(setup_failed(format!("Failed to create identity: {e}")));
            }
        };
        // Usually done before the recovery-phrase steps are.
        ratspeak_runtime::start_announce_stamp_for_new_identity(state, &hash, &key[..]);
        drop(key);
        // Persisting an identity is inactive. The acknowledged privacy/runtime
        // boundary must complete before this first identity becomes active.
        let app_state = Arc::clone(state);
        app_state.bump_identity_session_generation();
        crate::shutdown_rns_lxmf(&app_state)
            .await
            .map_err(|_| AppError::internal("identity activation boundary unavailable"))?;
        let ih = hash.clone();
        db::spawn_db(state.db.clone(), move |p| db::set_active_identity(&p, &ih))
            .await
            .map_err(|_| AppError::internal("identity activation task failed"))?
            .map_err(AppError::internal)?;
        (hash, lxmf_hash, Some(m))
    };

    let display_name = if display_name.is_empty() {
        ratspeak_common::default_display_name(&lxmf_hash)
    } else {
        display_name
    };
    let (ih, lh, dn) = (
        identity_hash.clone(),
        lxmf_hash.clone(),
        display_name.clone(),
    );
    db::spawn_db(state.db.clone(), move |p| {
        db::save_identity(&p, &ih, &lh, "Default", &dn)
    })
    .await
    .map_err(|_| AppError::internal("setup identity update task failed"))?;

    Ok(SetupOutcome {
        ok: true,
        error: None,
        identity: Some(SetupIdentity {
            identity_hash,
            lxmf_hash,
            display_name,
            mnemonic,
        }),
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::RestartAfterSetup)]
pub async fn api_setup_restart(state: State<'_, Arc<AppState>>) -> AppResult<Notice> {
    state.set_startup_stage("checking");
    let st: Arc<AppState> = Arc::clone(&state);
    tokio::spawn(async move {
        match crate::restart_rns_lxmf(Arc::clone(&st)).await {
            Ok(()) => crate::commands::ble::restore_ble_peer_if_requested(st).await,
            Err(_) => {
                tracing::error!(
                    reason = "setup_restart_aborted",
                    "setup restart aborted at lifecycle boundary"
                );
                st.set_startup_stage("error");
            }
        }
    });
    Ok(notice("Initializing..."))
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::SetForeground)]
#[tracing::instrument(
    level = "debug",
    name = "command.api_set_foreground",
    skip_all,
    fields(foreground = args.foreground),
)]
pub async fn api_set_foreground(
    state: State<'_, Arc<AppState>>,
    args: SetForegroundArgs,
) -> AppResult<ForegroundState> {
    apply_foreground_state(Arc::clone(state.inner()), args.foreground.unwrap_or(true)).await
}

/// Apply a native or IPC foreground transition through one ordered lifecycle
/// boundary. Platform callbacks call this directly instead of depending on a
/// running WebView JavaScript event loop.
pub async fn apply_foreground_state(state: Arc<AppState>, fg: bool) -> AppResult<ForegroundState> {
    let transition = state.begin_foreground_transition();
    apply_foreground_transition(state, fg, transition).await
}

/// Apply a foreground edge whose authority was allocated synchronously when
/// the platform event arrived. This prevents executor scheduling from
/// reordering a fast suspend/resume pair.
pub async fn apply_foreground_transition(
    state: Arc<AppState>,
    fg: bool,
    transition: u64,
) -> AppResult<ForegroundState> {
    if !state.is_current_foreground_transition(transition) {
        return Ok(ForegroundState {
            foreground: state.is_foreground(),
        });
    }
    #[cfg(all(feature = "lxst-voice", any(target_os = "android", target_os = "ios")))]
    if !fg && crate::voice_memo::cancel_recording(&state).await.is_err() {
        tracing::warn!(
            reason = "mobile_background_voice_memo_cancel_failed",
            "could not release voice memo capture while backgrounding"
        );
    }
    // Ending a Trace is a profile change; most foreground edges have none.
    if fg && state.activity.trace_expiry_due() {
        let _identity_lifecycle = state.identity_switch_lock.lock().await;
        let _activity_control = state.activity_control_lock.lock().await;
        state
            .activity
            .expire_trace_if_due()
            .await
            .map_err(|_| AppError::internal("activity lifecycle unavailable"))?;
    }
    let _ = set_foreground_state_if_current(&state, fg, transition);
    Ok(ForegroundState {
        foreground: state.is_foreground(),
    })
}

pub fn set_foreground_state(state: &Arc<AppState>, fg: bool) {
    let transition = state.begin_foreground_transition();
    let _ = set_foreground_state_if_current(state, fg, transition);
}

pub fn set_foreground_state_if_current(state: &Arc<AppState>, fg: bool, transition: u64) -> bool {
    if !state.is_current_foreground_transition(transition) {
        return false;
    }
    let was = state
        .is_foreground
        .swap(fg, std::sync::atomic::Ordering::Relaxed);
    if fg != was {
        state.foreground_changed.notify_waiters();
    }
    if fg && !was {
        tracing::info!("lifecycle: foreground resume — waking LXMF ticker + stats poll");
        state.request_poll_now();
        state.nudge_inbox_check();
        state.wake_waiting(ratspeak_runtime::lxmf::WakeEvent::Resumed);
        // Reset send-time clock to avoid false timeouts after iOS suspend.
        let reset_count = state.reset_message_send_times_on_resume();
        if reset_count > 0 {
            tracing::info!(
                count = reset_count,
                "lifecycle: reset {} in-flight message timeout timers on resume",
                reset_count
            );
        }
        // Apple BLE: prune stale discovery state on resume.
        #[cfg(all(feature = "ble", any(target_os = "ios", target_os = "macos")))]
        rns_interface::ble_central_apple_connect::on_app_did_become_active();
    } else if !fg && was {
        tracing::info!("lifecycle: background — throttling begins");
        #[cfg(all(feature = "ble", any(target_os = "ios", target_os = "macos")))]
        rns_interface::ble_central_apple_connect::on_app_will_resign_active();
    }
    true
}

fn clear_cached_path_stats(state: &AppState) {
    let revision = ratspeak_runtime::path_index_revision(state);
    let stats = {
        let mut guard = match state.last_stats.write() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let Some(stats) = guard.as_mut() else {
            return;
        };
        stats.path_table.clear();
        stats.path_index_revision = revision;
        stats.path_table_total = 0;
        stats.path_table_truncated = false;
        stats.clone()
    };
    state.publish_stats(&stats);
}

/// Every route by destination, with the revision `path_index_delta` builds on.
#[ratspeak_host_macros::command(contract = ratspeak_api::network::GetPathIndex)]
pub async fn get_path_index(
    state: State<'_, Arc<AppState>>,
) -> AppResult<ratspeak_api::network::PathIndex> {
    let state = Arc::clone(&state);
    let snapshot = tokio::task::spawn_blocking(move || {
        state
            .lxmf
            .lock()
            .ok()
            .and_then(|lxmf| lxmf.as_ref().map(|mgr| mgr.path_index_snapshot()))
    })
    .await
    .ok()
    .flatten();
    Ok(snapshot.unwrap_or_default())
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::ClearPaths)]
pub async fn api_clear_paths(state: State<'_, Arc<AppState>>) -> AppResult<PathsCleared> {
    let handle = {
        let rns = state.rns.read().ok();
        rns.as_ref()
            .and_then(|r| r.as_ref())
            .map(|mgr| mgr.handle.clone())
    };

    let mut cleared = 0i64;
    if let Some(handle) = handle {
        if let Some(rns_transport::messages::TransportQueryResponse::IntResult(n)) = handle
            .query_control(rns_transport::messages::TransportQuery::DropPathTable)
            .await
        {
            cleared += n;
        }
        if handle.instance_mode == rns_runtime::reticulum::InstanceMode::Client
            && let Some(rns_transport::messages::TransportQueryResponse::IntResult(n)) = handle
                .query_transport(rns_transport::messages::TransportQuery::DropPathTable)
                .await
        {
            cleared += n;
        }
        if let Some(rns_transport::messages::TransportQueryResponse::PathTable(entries)) = handle
            .query_control(rns_transport::messages::TransportQuery::GetPathTable)
            .await
        {
            for entry in entries {
                let _ = handle
                    .query_control(rns_transport::messages::TransportQuery::DropPath {
                        dest: entry.hash,
                    })
                    .await;
                cleared += 1;
            }
        }
    }

    state
        .path_activity_baselined
        .store(false, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut lxmf) = state.lxmf.lock()
        && let Some(mgr) = lxmf.as_mut()
    {
        mgr.clear_routes();
    }
    clear_cached_path_stats(&state);
    state.emit::<events::PathsCleared>(&PathsCleared { cleared });
    state.request_poll_now();

    Ok(PathsCleared { cleared })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::ClearAnnounces)]
pub async fn api_clear_announces(state: State<'_, Arc<AppState>>) -> AppResult<AnnouncesCleared> {
    let handle = {
        let rns = state.rns.read().ok();
        rns.as_ref()
            .and_then(|r| r.as_ref())
            .map(|mgr| mgr.handle.clone())
    };

    let mut recent_cleared = 0i64;
    if let Some(handle) = handle {
        if let Some(rns_transport::messages::TransportQueryResponse::IntResult(n)) = handle
            .query_transport(rns_transport::messages::TransportQuery::DropRecentAnnounces)
            .await
        {
            recent_cleared += n;
        }
        if handle.instance_mode == rns_runtime::reticulum::InstanceMode::Client
            && let Some(rns_transport::messages::TransportQueryResponse::IntResult(n)) = handle
                .query_control(rns_transport::messages::TransportQuery::DropRecentAnnounces)
                .await
        {
            recent_cleared += n;
        }
        let _ = handle
            .query_control(rns_transport::messages::TransportQuery::DropAnnounceQueues)
            .await;
    }

    if let Ok(mut announces) = state.announce_history.write() {
        announces.clear();
    }
    if let Ok(mut seen) = state.seen_announce_hashes.lock() {
        seen.clear();
    }
    state
        .announce_activity_baselined
        .store(false, std::sync::atomic::Ordering::Relaxed);

    let peers_cleared = db::spawn_db(state.db.clone(), |p| {
        db::clear_discovered_identity_activity(&p)
    })
    .await
    .unwrap_or_else(|_| {
        tracing::error!(reason = "task_panicked", "clear_announces db task panicked");
        0
    });
    let cleared = AnnouncesCleared {
        recent_cleared,
        peers_cleared,
    };
    state.emit::<events::AnnouncesCleared>(&cleared);
    state.request_poll_now();

    Ok(cleared)
}

/// Tells every app what a bulk delete removed before the lists it re-sends:
/// events arrive in order, so an app drops only what it held from before.
/// Call once the delete has committed.
fn announce_identity_data_cleared(state: &AppState, messages: bool, contacts: bool) {
    state.invalidate_conversation_lists();
    state.emit::<events::IdentityDataCleared>(&IdentityDataCleared { messages, contacts });
}

/// Bulk deletes change what every attached app shows, so re-send the lists,
/// unless the identity changed since `generation`, taken before the delete.
/// The caller has released its lifecycle guard: the spawned conversation
/// broadcast takes the lock itself.
async fn broadcast_identity_data(state: &Arc<AppState>, generation: u64, identity_id: String) {
    let lists = db::spawn_db(state.db.clone(), move |p| {
        let conn = p.get().ok()?;
        let contacts = format_contacts_list(db::get_all_contacts_conn(&conn, &identity_id));
        let unread = db::alerting_unread_total_conn(&conn, &identity_id);
        Some((contacts, unread))
    })
    .await
    .ok()
    .flatten();
    let _lifecycle = state.identity_switch_lock.lock_routine().await;
    if state.current_identity_session_generation() != generation {
        return;
    }
    if let Some((contacts, unread)) = lists {
        state.emit::<events::ContactsUpdate>(&contacts);
        state.emit::<events::UnreadTotal>(&UnreadCount { count: unread });
    }
    crate::commands::messaging::broadcast_conversations(Arc::clone(state));
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::ClearMessages)]
pub async fn api_clear_messages(state: State<'_, Arc<AppState>>) -> AppResult<()> {
    // Bound to the identity the user saw, not to one that took over meanwhile.
    let generation = state.current_identity_session_generation();
    let deletion = Arc::new(
        ratspeak_runtime::propagation_recovery::begin_download_deletion(Arc::clone(&state)).await,
    );
    if state.current_identity_session_generation() != generation {
        return Err(AppError::conflict("Identity changed"));
    }
    let identity_id = active_identity_id(&state);
    if identity_id.is_empty() {
        return Err(AppError::conflict("No active identity"));
    }
    let id_for_db = identity_id.clone();
    let worker_state = Arc::clone(&state);
    let files = db::spawn_db_with_lease(state.db.clone(), Arc::clone(&deletion), move |_p| {
        let deleted = ratspeak_runtime::propagation_recovery::delete_messages(
            &worker_state,
            &id_for_db,
            None,
        )?;
        announce_identity_data_cleared(&worker_state, true, false);
        Ok::<_, db::admission::AdmissionDbError>(deleted.remove_files())
    })
    .await
    .map_err(|_| AppError::internal("message deletion worker failed"))?
    .map_err(|error| AppError::database_unavailable(error.to_string()))?;
    drop(deletion);
    broadcast_identity_data(&state, generation, identity_id).await;
    files.map_err(super::shared::files_not_removed)?;
    Ok(())
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::ClearContacts)]
pub async fn api_clear_contacts(state: State<'_, Arc<AppState>>) -> AppResult<()> {
    let generation = state.current_identity_session_generation();
    let lifecycle = state.identity_switch_lock.lock_routine().await;
    if state.current_identity_session_generation() != generation {
        return Err(AppError::conflict("Identity changed"));
    }
    let identity_id = active_identity_id(&state);
    if identity_id.is_empty() {
        return Err(AppError::conflict("No active identity"));
    }
    // Blocks stay: their network blocks can only be lifted through them.
    let id1 = identity_id.clone();
    db::spawn_db(state.db.clone(), move |p| db::clear_all_contacts(&p, &id1))
        .await
        .unwrap_or_else(|_| {
            tracing::error!(reason = "task_panicked", "clear_contacts db task panicked");
            Default::default()
        });
    announce_identity_data_cleared(&state, false, true);
    drop(lifecycle);
    broadcast_identity_data(&state, generation, identity_id).await;
    Ok(())
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::ResetDatabase)]
#[tracing::instrument(level = "debug", name = "command.api_reset_database", skip_all)]
pub async fn api_reset_database(state: State<'_, Arc<AppState>>) -> AppResult<()> {
    let generation = state.current_identity_session_generation();
    let deletion = Arc::new(
        ratspeak_runtime::propagation_recovery::begin_download_deletion(Arc::clone(&state)).await,
    );
    if state.current_identity_session_generation() != generation {
        return Err(AppError::conflict("Identity changed"));
    }
    let identity_id = active_identity_id(&state);
    if identity_id.is_empty() {
        return Err(AppError::conflict("No active identity"));
    }
    let id1 = identity_id.clone();
    let worker_state = Arc::clone(&state);
    let deleted = db::spawn_db_with_lease(state.db.clone(), Arc::clone(&deletion), move |_p| {
        ratspeak_runtime::propagation_recovery::delete_messages(&worker_state, &id1, None)
    })
    .await
    .map_err(|_| AppError::internal("message deletion worker failed"))?
    .map_err(|error| AppError::database_unavailable(error.to_string()))?;
    let id2 = identity_id.clone();
    db::spawn_db_with_lease(state.db.clone(), Arc::clone(&deletion), move |p| {
        db::clear_all_contacts(&p, &id2)
    })
    .await
    .unwrap_or_else(|_| {
        tracing::error!(
            reason = "task_panicked",
            "reset_database clear_contacts panicked"
        );
        Default::default()
    });
    // Blocks stay, as in api_clear_contacts.
    announce_identity_data_cleared(&state, true, true);
    let files = db::spawn_db_with_lease(state.db.clone(), Arc::clone(&deletion), move |_p| {
        deleted.remove_files()
    })
    .await
    .map_err(|_| AppError::internal("message file removal worker failed"));
    drop(deletion);
    broadcast_identity_data(&state, generation, identity_id).await;
    files?.map_err(super::shared::files_not_removed)?;
    Ok(())
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::FactoryReset)]
#[tracing::instrument(level = "debug", name = "command.api_factory_reset", skip_all)]
pub async fn api_factory_reset(state: State<'_, Arc<AppState>>) -> AppResult<Notice> {
    let identity_lifecycle = Arc::new(state.identity_switch_lock.lock_owned().await);
    super::shared::forget_shared_text_drafts(&state, None).await?;
    // Capture config_dir before shutdown wipes RNS.
    let rns_config_dir = active_rns_config_dir(&state);
    let app_private_rns_config_dir = state
        .config
        .uses_app_private_rns_config_dir()
        .then(|| state.config.rns_config_dir.clone());

    let app_state = Arc::clone(state.inner());
    crate::shutdown_rns_lxmf(&app_state)
        .await
        .map_err(|_| AppError::internal("factory reset lifecycle boundary unavailable"))?;
    // Every identity goes, and every unlock and auto-lock with it.
    state.release_retained_identity_except("");
    state.disarm_auto_lock();
    state.clear_pending_hw_pin();
    state.set_hw_locked(None);
    state.set_hw_last_error(None);
    // The settings naming them go next; the protected store keeps nothing.
    let kept = ratspeak_runtime::network_ownership::forget_all_credentials(&state).await;
    if kept > 0 {
        tracing::warn!(
            kept,
            reason = "remove_credentials_failed",
            "Factory reset: shared-instance credentials left in protected storage"
        );
    }

    db::spawn_db_with_lease(state.db.clone(), Arc::clone(&identity_lifecycle), |pool| {
        if let Ok(conn) = pool.get() {
            for table in db::RESET_TABLES {
                let _ = conn.execute(&format!("DELETE FROM {}", table), []);
            }
            let _ = conn.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('rebuild')",
                [],
            );
            let _ = conn.execute("VACUUM", []);
        }
        // After the wipe, so no reader caches what it removed.
        db::note_identity_tables_changed();
    })
    .await
    .unwrap_or_else(|_| {
        tracing::error!(reason = "task_panicked", "factory_reset db wipe panicked");
        Default::default()
    });

    // Bulk fs wipe; keep off the runtime.
    let data_dir = state.config.data_dir.clone();
    let browser_access_dir = state.config.data_root.join(crate::host::BROWSER_ACCESS_DIR);
    let lifecycle = Arc::clone(&identity_lifecycle);
    tokio::task::spawn_blocking(move || {
        let _lifecycle = lifecycle;
        crate::lxmf::clear_identity_storage_namespace(&data_dir)?;
        // Browser access's TLS keys, firmware bundles and abandoned stages.
        for dir in [
            browser_access_dir,
            data_dir.join("rsnode-updates"),
            data_dir.join("attachment-staging"),
        ] {
            if dir.exists() && std::fs::remove_dir_all(&dir).is_err() {
                tracing::warn!(
                    reason = "remove_profile_dir_failed",
                    "Factory reset: failed to remove a profile folder"
                );
            }
        }
        let ratchet_dir = data_dir.join("ratchets");
        if ratchet_dir.exists() && std::fs::remove_dir_all(&ratchet_dir).is_err() {
            tracing::warn!(
                reason = "remove_ratchets_failed",
                "Factory reset: failed to remove ratchets dir"
            );
        }
        let files_dir = data_dir.join("files");
        if files_dir.exists() && std::fs::remove_dir_all(&files_dir).is_err() {
            tracing::warn!(
                reason = "remove_files_failed",
                "Factory reset: failed to remove files dir"
            );
        }
        let hub_dir = data_dir.join("channel_hub");
        if hub_dir.exists() && std::fs::remove_dir_all(&hub_dir).is_err() {
            tracing::warn!(
                reason = "remove_channel_hub_failed",
                "Factory reset: failed to remove channel hub keys"
            );
        }
        if let Some(rns_dir) = app_private_rns_config_dir
            && rns_dir.exists()
            && std::fs::remove_dir_all(&rns_dir).is_err()
        {
            tracing::warn!(
                reason = "remove_config_failed",
                "Factory reset: failed to remove app-private Reticulum config"
            );
        }
        if let Ok(entries) = std::fs::read_dir(&data_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "key")
                    && std::fs::remove_file(&path).is_err()
                {
                    tracing::warn!(
                        reason = "remove_key_failed",
                        "Factory reset: failed to remove key file"
                    );
                }
                if path.file_name().is_some_and(|n| n == "identity")
                    && std::fs::remove_file(&path).is_err()
                {
                    tracing::warn!(
                        reason = "remove_identity_failed",
                        "Factory reset: failed to remove identity file"
                    );
                }
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(reset_identity_storage_error)?
    .map_err(reset_identity_storage_error)?;

    let storage_dir = rns_config_dir.join("storage");
    if storage_dir.exists() && std::fs::remove_dir_all(&storage_dir).is_err() {
        tracing::warn!(
            reason = "remove_storage_failed",
            "Factory reset: failed to remove RNS storage dir"
        );
    }
    // The bridge's settings and identity went with the wipe.
    state.bridge.forget();

    if let Ok(mut announces) = state.announce_history.write() {
        announces.clear();
    }
    state
        .path_activity_baselined
        .store(false, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut seen) = state.seen_announce_hashes.lock() {
        seen.clear();
    }
    state
        .announce_activity_baselined
        .store(false, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut times) = state.message_send_times.lock() {
        times.clear();
    }
    if let Ok(mut map) = state.msg_id_map.lock() {
        map.clear();
    }
    if let Ok(mut sig) = state.session_shutdown.write() {
        *sig = rns_runtime::lifecycle::ShutdownSignal::new();
    }
    state.set_startup_stage("ready");
    state.emit::<events::SystemStatus>(&SystemStatus {
        status: "stopped".to_string(),
        error: None,
    });
    state.emit::<events::IdentityReset>(&IdentityReset { restarting: true });

    Ok(notice("Factory reset complete. Returning to setup..."))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Identity key, vault or phrase files under `data_dir`'s identities.
    fn identity_files(data_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(data_dir.join("identities"))
            .unwrap()
            .flatten()
            .flat_map(|entry| {
                ["identity", "identity.enc", "identity.seed"].map(|name| entry.path().join(name))
            })
            .filter(|path| path.exists())
            .collect()
    }

    // Setup succeeds only once the phrase it shows is stored: while another
    // identity encryption holds the vault, it creates nothing.
    #[test]
    fn setup_creates_no_identity_until_its_recovery_phrase_can_be_stored() {
        let _serial = super::super::identity::tests::VAULT_TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let root = tempfile::tempdir().unwrap();
                crate::lxmf::initialize_storage_namespace(root.path()).unwrap();
                let pool = db::init_pool(root.path()).unwrap();
                db::init_schema(&pool).unwrap();
                let state = Arc::new(AppState::new(
                    crate::config::DashboardConfig::new(root.path().into()),
                    pool,
                    Arc::new(ratspeak_common::NoopEmitter),
                ));
                let busy = ratspeak_runtime::vault::try_acquire_job().unwrap();
                let refused = api_setup_complete(
                    crate::State::new(&state),
                    SetupCompleteArgs { display_name: None },
                )
                .await;
                assert_eq!(refused.unwrap_err().code, "service_unavailable");
                assert!(db::get_all_identities(&state.db).is_empty());
                assert!(db::get_active_identity(&state.db).unwrap().is_none());
                assert!(identity_files(&state.config.data_dir).is_empty());

                drop(busy);
                let created = api_setup_complete(
                    crate::State::new(&state),
                    SetupCompleteArgs { display_name: None },
                )
                .await
                .unwrap()
                .identity
                .unwrap();
                let directory = state
                    .config
                    .data_dir
                    .join("identities")
                    .join(&created.identity_hash);
                assert_eq!(
                    ratspeak_runtime::vault::reveal_mnemonic(&directory, None)
                        .unwrap()
                        .as_str(),
                    created.mnemonic.as_ref().unwrap().expose()
                );
            });
    }

    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<String>>);

    impl ratspeak_common::Emitter for Recorder {
        fn try_emit(
            &self,
            event: &str,
            _payload: serde_json::Value,
        ) -> Result<(), ratspeak_common::EmitError> {
            self.0.lock().unwrap().push(event.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn bulk_delete_lists_go_out_only_for_the_identity_they_were_read_for() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(dir.path()).unwrap();
        db::init_schema(&pool).unwrap();
        let recorder = Arc::new(Recorder::default());
        let state = Arc::new(AppState::new(
            crate::config::DashboardConfig::new(dir.path().to_path_buf()),
            pool,
            Arc::clone(&recorder) as Arc<dyn ratspeak_common::Emitter>,
        ));
        let read_for = state.current_identity_session_generation();
        state.bump_identity_session_generation();
        broadcast_identity_data(&state, read_for, "aa".repeat(16)).await;
        assert!(recorder.0.lock().unwrap().is_empty());

        let current = state.current_identity_session_generation();
        broadcast_identity_data(&state, current, "aa".repeat(16)).await;
        let sent = recorder.0.lock().unwrap().clone();
        assert_eq!(sent[..2], ["contacts_update", "unread_total"]);
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::GetNetworkMigrationStatus)]
pub async fn get_network_migration_status(
    state: State<'_, Arc<AppState>>,
) -> AppResult<Option<ratspeak_api::system::NetworkMigration>> {
    state
        .network_migration
        .lock()
        .map_err(|_| AppError::internal("Migration status unavailable"))?
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| AppError::internal("Migration status could not be read"))
}

fn failed_migration(state: &AppState) -> AppResult<()> {
    if state
        .network_migration
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .is_some_and(|s| s["state"] == "failed")
    {
        Ok(())
    } else {
        Err(AppError::conflict(
            "There is no failed network data move to recover.",
        ))
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::RetryNetworkMigration)]
pub async fn retry_network_migration(
    state: State<'_, Arc<AppState>>,
) -> AppResult<ratspeak_api::Ack> {
    recover_network_migration(state.inner(), false).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::system::SkipNetworkMigration)]
pub async fn skip_network_migration(
    state: State<'_, Arc<AppState>>,
    confirmed: bool,
) -> AppResult<ratspeak_api::Ack> {
    if !confirmed {
        return Err(AppError::bad_request(
            "Confirm continuing without the earlier network data.",
        ));
    }
    recover_network_migration(state.inner(), true).await
}

async fn recover_network_migration(
    state: &Arc<AppState>,
    skip: bool,
) -> AppResult<ratspeak_api::Ack> {
    let origin = state.activity_request_fence();
    let _identity = state.identity_switch_lock.lock().await;
    if !state.is_current_activity_request_fence_after_identity_lock(origin) {
        return Err(AppError::conflict("The identity changed; try again."));
    }
    failed_migration(state)?;
    if skip {
        let st = Arc::clone(state);
        tokio::task::spawn_blocking(move || {
            ratspeak_runtime::network_migration::discard_remaining(&st)
        })
        .await
        .map_err(|_| AppError::internal("Network data removal task failed"))?
        .map_err(|_| AppError::internal("Earlier network data could not be removed"))?;
    }
    state.set_startup_stage("checking");
    ratspeak_runtime::restart_rns_lxmf_locked(state)
        .await
        .map_err(|_| AppError::internal("Network restart could not complete safely"))?;
    Ok(ratspeak_api::Ack { ok: true })
}
