//! Ratspeak Core host: the command registry, the event bus and the IPC
//! server over the runtime. No UI toolkit; every app reaches it through
//! `ratspeak-ipc`.

// Holding `std::sync::MutexGuard` / `RwLockGuard` across `.await` breaks
// `Send` bounds or stalls the executor.
#![warn(clippy::await_holding_lock)]

pub mod browser;
pub mod client_alerts;
pub mod commands;
pub mod config;
pub mod dispatch;
pub mod embedded;
pub mod error;
pub mod events;
pub mod handover_check;
pub mod host;
pub mod limits;
/// The main-thread helper rsReticulum's command-line tools share.
pub use rns_interface::main_thread;
pub mod memory;
#[cfg(feature = "lxst-voice")]
mod microphone;
pub mod offline;
mod orphan_call;
pub mod process;
pub mod profile_move;
pub mod protect;
pub use ratspeak_vault::recovery;
pub mod registry;
pub mod server;
mod state_handle;
#[cfg(feature = "web-gateway")]
pub mod web_gateway;

pub use client_alerts::{AlertSink, ClientAlert};
pub use dispatch::{Binary, Reply, dispatch};
pub use host::{ClientTrust, HostOptions};
pub use limits::HostLimits;
pub use memory::MemoryPressure;
pub use ratspeak_vault as vault;
pub use ratspeak_vault::opened::KeystoreChoice;
pub use state_handle::State;

// Re-export runtime modules so internal `crate::*` paths in commands keep
// resolving after the runtime/Tauri split.
pub use ratspeak_db as db;
pub use ratspeak_db::static_nodes;
/// Photos an app prepares in its own process (Ratspeak on iPhone, as Ratspeak Core's client).
#[cfg(target_os = "ios")]
pub use ratspeak_runtime::image_attachment;
#[cfg(target_os = "ios")]
pub use ratspeak_runtime::platform_ios;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub use ratspeak_runtime::shutdown_ble_peer_for_exit;
#[cfg(feature = "lxst-voice")]
pub use ratspeak_runtime::voice;
#[cfg(feature = "lxst-voice")]
pub use ratspeak_runtime::voice_memo;
pub use ratspeak_runtime::{
    AnnounceSendDisposition, any_interface_online_cached, apply_lxmf_settings_from_state,
    finish_shutdown, init_rns_lxmf, maybe_opportunistic_announce_before_user_send,
    maybe_opportunistic_announce_before_user_send_from_origin, reset_activity_for_shutdown,
    restart_rns_lxmf, send_announce_from_origin, send_announce_from_state,
    send_manual_announce_from_origin, send_manual_announce_from_state,
    send_typed_announce_from_origin, shutdown_rns_lxmf, start_channel_hub_service,
};
pub use ratspeak_runtime::{
    announce, announce_handlers, audio_device, bridge, channel_hub, channels, helpers,
    identity_prune, lxmf, mobile_platform, profile, propagation, rns, rns_config, state,
};

use std::sync::Arc;

use ratspeak_common::Emitter;
use state::AppState;

/// [`init_core_with`] the desktop's limits.
pub async fn init_core(
    data_dir: std::path::PathBuf,
    emitter: Arc<dyn Emitter>,
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    init_core_with(data_dir, emitter, &HostLimits::desktop()).await
}

/// Init storage (taking the profile owner lock), the DB pool and schema, and
/// AppState, then spawn `init_rns_lxmf`. The emitter is installed before any
/// background task can emit.
pub async fn init_core_with(
    data_dir: std::path::PathBuf,
    emitter: Arc<dyn Emitter>,
    limits: &HostLimits,
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    init_core_as(data_dir, emitter, limits, profile::Profile::PLATFORM).await
}

/// [`init_core_with`] for a host that runs as `profile`.
pub async fn init_core_as(
    data_dir: std::path::PathBuf,
    emitter: Arc<dyn Emitter>,
    limits: &HostLimits,
    profile: profile::Profile,
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    // Windows may need to publish a fresh sibling during crash reconciliation.
    // Establish roots before configuration or SQLite can hold live handles.
    let storage_root = data_dir.clone();
    tokio::task::spawn_blocking(move || lxmf::initialize_storage_namespace(&storage_root))
        .await
        .map_err(|_| std::io::Error::other("storage namespace task panicked"))??;
    let config = config::DashboardConfig::new(data_dir.clone());

    let data_dir_for_pool = data_dir.clone();
    let pool_config = limits.db_pool;
    let db_pool =
        tokio::task::spawn_blocking(move || db::init_pool_with(&data_dir_for_pool, pool_config))
            .await
            .map_err(|_| std::io::Error::other("database pool task panicked"))??;
    // The offline host never migrates or renames: its schema is checked exact before this.
    if profile.is_offline() {
        return Ok(offline_state(config, db_pool, emitter, limits, &data_dir).await);
    }
    let pool_for_schema = db_pool.clone();
    db::spawn_db(pool_for_schema, |p| db::init_schema(&p))
        .await
        .map_err(|_| std::io::Error::other("database schema task panicked"))??;
    // Retire only the exact pre-1.1 generated names before loading or announcing an identity.
    match db::spawn_db(db_pool.clone(), |pool| {
        db::rename_placeholder_identity_names(&pool)
    })
    .await
    {
        Ok(Ok(0)) => {}
        Ok(Ok(renamed)) => tracing::info!(
            renamed,
            reason = "placeholder_names",
            "renamed default identity names"
        ),
        _ => tracing::warn!(
            reason = "placeholder_names",
            "could not rename default identity names"
        ),
    }
    commands::system::resume_diagnostic_log(&db_pool).await;

    let app_state = Arc::new(AppState::with_limits(
        config.clone(),
        db_pool,
        emitter,
        ratspeak_runtime::limits::RuntimeLimits {
            profile,
            ..limits.runtime_limits()
        },
    ));
    load_lock(&app_state).await;
    app_state.set_startup_stage("checking");
    app_state
        .bridge
        .set_page_host(Arc::new(commands::bridge::PageActions::new(&app_state)));

    // Relay typed BLE pairing/product events. Raw ble_diag strings are never
    // forwarded across IPC.
    commands::ble::spawn_ble_event_broadcaster(&app_state);

    // Relay AutoInterface events → `auto_unavailable` / `auto_carrier_state`.
    commands::interfaces::spawn_auto_event_broadcaster(&app_state);

    // Saved connections Reticulum detached after a failed verification come back.
    commands::interfaces::spawn_interface_reattacher(&app_state);

    spawn_lxmf_fault_restarts(&app_state);
    commands::network_status::spawn_network_status_publisher(&app_state);

    let init_state = app_state.clone();
    let init_data_dir = data_dir.clone();
    let setup_only = !ratspeak_runtime::has_identity_material(&init_data_dir.join(".ratspeak"));
    let start = async move {
        {
            let _identity_lifecycle = init_state.identity_switch_lock.lock().await;
            init_rns_lxmf(Arc::clone(&init_state), init_data_dir).await;
        }
        commands::ble::restore_ble_peer_if_requested(init_state).await;
    };
    // A new profile can accept its first identity immediately after Host::start.
    // Finish the short setup transition before serving those requests.
    if setup_only {
        start.await;
    } else {
        tokio::spawn(start);
    }

    Ok(app_state)
}

/// The offline host's state: storage alone, no runtime, its stage `offline`.
/// A protected identity stays locked: unlocking needs Ratspeak Core.
async fn offline_state(
    config: config::DashboardConfig,
    db_pool: db::DbPool,
    emitter: Arc<dyn Emitter>,
    limits: &HostLimits,
    data_dir: &std::path::Path,
) -> Arc<AppState> {
    commands::system::resume_diagnostic_log(&db_pool).await;
    let state = Arc::new(AppState::with_limits(
        config,
        db_pool,
        emitter,
        ratspeak_runtime::limits::RuntimeLimits {
            profile: profile::Profile::Offline,
            ..limits.runtime_limits()
        },
    ));
    let active = helpers::active_identity_id(&state);
    if !active.is_empty() && offline::identity_protected(data_dir, &active) {
        state.set_hw_locked(Some(active));
    }
    load_lock(&state).await;
    state.set_startup_stage("offline");
    state
}

/// The app's lock, before anything is served.
async fn load_lock(state: &Arc<AppState>) {
    let loading = Arc::clone(state);
    let _ = tokio::task::spawn_blocking(move || loading.load_app_lock()).await;
    state.watch_app_lock();
}

/// A run whose LXMF manager a panic poisoned restarts as
/// onboarding's restart does; its outbox sends again. The host stays up, so
/// every platform recovers alike, whatever supervises the process.
fn spawn_lxmf_fault_restarts(state: &Arc<AppState>) {
    let mut faults = state.lxmf_faults();
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        while faults.changed().await.is_ok() {
            let Some(state) = state.upgrade() else {
                return;
            };
            let run = *faults.borrow_and_update();
            match ratspeak_runtime::recover_lxmf_fault(&state, run).await {
                Ok(true) => commands::ble::restore_ble_peer_if_requested(state).await,
                Ok(false) => {}
                Err(_) => {
                    tracing::error!(
                        reason = "fault_restart_failed",
                        "the network did not restart after an LXMF fault"
                    );
                }
            }
        }
    });
}
