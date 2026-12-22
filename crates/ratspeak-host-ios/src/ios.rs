//! The host inside the packet tunnel. The provider starts and stops it and
//! reads its phase and counters for its memory log; apps reach it over the
//! socket in the App Group, Ratspeak Core's with the run's token. Nothing
//! here depends on a window.

use std::ffi::{CStr, c_char};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, RwLock};
use std::time::{Duration, Instant};

use ratspeak_host::embedded::{self, Outcome, Serving};
use ratspeak_host::profile::Profile;
use ratspeak_host::server::Server;
use ratspeak_host::state::AppState;
use ratspeak_host::{ClientTrust, HostLimits, HostOptions, MemoryPressure};
use ratspeak_ipc::Endpoint;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::clients::{self, TunnelAlerts};
use crate::policy::{
    Counters, DbLoad, Failure, Phase, build_json, busy_retry, next_call_audio, write_c_string,
};

const STOP_WAIT: Duration = embedded::STOP_WAIT;
/// How long a memory-log read waits for Reticulum's transport to count its tables.
const TABLES_WAIT: Duration = Duration::from_millis(250);

static PHASE: AtomicI32 = AtomicI32::new(Phase::Stopped as i32);
static FAILURE: AtomicU8 = AtomicU8::new(0);
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static SERVING: RwLock<Option<Serving>> = RwLock::new(None);
static PROCESS: Once = Once::new();

struct Running {
    stop: Arc<Stop>,
    thread: std::thread::JoinHandle<()>,
}

/// A run's stop, heard by the attempt serving and by a wait between tries.
#[derive(Default)]
struct Stop {
    requested: Mutex<bool>,
    wake: Condvar,
    attempt: Mutex<Option<oneshot::Sender<()>>>,
}

impl Stop {
    fn request(&self) {
        let mut requested = self
            .requested
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *requested = true;
        if let Some(attempt) = self
            .attempt
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = attempt.send(());
        }
        self.wake.notify_all();
    }

    /// The next attempt's stop, or `None` once a stop was asked for.
    fn arm(&self) -> Option<oneshot::Receiver<()>> {
        let requested = self
            .requested
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *requested {
            return None;
        }
        let (send, receive) = oneshot::channel();
        *self
            .attempt
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(send);
        Some(receive)
    }

    /// Waits `wait`; true when a stop came first.
    fn wait(&self, wait: Duration) -> bool {
        let requested = self
            .requested
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (requested, _) = self
            .wake
            .wait_timeout_while(requested, wait, |requested| !*requested)
            .unwrap_or_else(|error| error.into_inner());
        *requested
    }
}

/// Starts the host on its own thread and returns at once; the outcome is
/// [`ratspeak_host_ios_state`]. A second start while one runs is ignored.
///
/// # Safety
/// Each argument is NULL or a NUL-terminated string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_start(
    data_root: *const c_char,
    socket_path: *const c_char,
    version: *const c_char,
) -> i32 {
    // SAFETY: the caller's contract above.
    let (data_root, socket_path, version) =
        unsafe { (text(data_root), text(socket_path), text(version)) };
    let (Some(data_root), Some(socket_path)) = (absolute(data_root), absolute(socket_path)) else {
        return -1;
    };
    let version = version
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| ratspeak_common::version::display_version().to_owned());
    PROCESS.call_once(|| {
        ratspeak_ipc::ignore_broken_pipes();
        ratspeak_host::process::harden();
        let _ = ratspeak_diagnostics::init("host");
        ratspeak_vault::on_low_memory(release_memory);
    });
    let Ok(mut running) = RUNNING.lock() else {
        return -1;
    };
    if running
        .as_ref()
        .is_some_and(|run| !run.thread.is_finished())
    {
        return 1;
    }
    if let Some(finished) = running.take() {
        let _ = finished.thread.join();
    }
    set_phase(Phase::Starting, None);
    let stop = Arc::new(Stop::default());
    let stopped = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("ratspeak-host".into())
        .spawn(move || run_host(data_root, socket_path, version, &stopped));
    match spawned {
        Ok(thread) => *running = Some(Running { stop, thread }),
        Err(_) => set_phase(Phase::Failed, Some(Failure::Storage)),
    }
    0
}

/// Stops the host and waits for it, within `STOP_WAIT`.
#[unsafe(no_mangle)]
pub extern "C" fn ratspeak_host_ios_stop() {
    let Some(Running { stop, thread }) = RUNNING.lock().ok().and_then(|mut run| run.take()) else {
        return;
    };
    stop.request();
    let deadline = Instant::now() + STOP_WAIT;
    while !thread.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if thread.is_finished() {
        let _ = thread.join();
    } else {
        tracing::warn!(
            reason = "host_stop_timeout",
            "the host did not stop in time"
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ratspeak_host_ios_state() -> i32 {
    PHASE.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
pub extern "C" fn ratspeak_host_ios_failure() -> *const c_char {
    Failure::from_code(FAILURE.load(Ordering::Acquire))
        .map_or(std::ptr::null(), |failure| failure.name().as_ptr())
}

/// The ring, SQLite's caches and staged attachments give memory back
/// ([`MemoryPressure`]); any thread, never waits.
#[unsafe(no_mangle)]
pub extern "C" fn ratspeak_host_ios_memory_pressure(level: i32) {
    if let Some((_, server, _, _)) = serving() {
        server.memory_pressure(MemoryPressure::from_level(level));
    }
}

/// # Safety
/// `out` is NULL or valid for writes of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_counters(out: *mut c_char, len: usize) -> usize {
    if out.is_null() || len == 0 {
        return 0;
    }
    let Some((state, server, runtime, limits)) = serving() else {
        return 0;
    };
    let json = counters(&state, &server, &runtime, &limits).to_json();
    // SAFETY: the caller's contract above.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len) };
    write_c_string(&json, out)
}

/// What this build opens, for `host-state.json`: the newest profile schema,
/// the API it serves, and that it opens an encrypted profile. Answers with or
/// without a host.
///
/// # Safety
/// `out` is NULL or valid for writes of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_build(out: *mut c_char, len: usize) -> usize {
    if out.is_null() || len == 0 {
        return 0;
    }
    let json = build_json(
        ratspeak_host::db::adoption::CURRENT_SCHEMA,
        &ratspeak_ipc::API_VERSION.to_string(),
    );
    // SAFETY: the caller's contract above.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len) };
    write_c_string(&json, out)
}

/// The oldest call audio summary after `after` (0 for the first) as one JSON
/// object, NUL-terminated in `out`, with its sequence number in `seq`; returns
/// its length, or 0 when there is none, no host serves, or it does not fit
/// (`seq` still moves past it).
///
/// # Safety
/// `seq` is NULL or valid for one write; `out` is NULL or valid for writes of
/// `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_call_audio(
    after: u64,
    seq: *mut u64,
    out: *mut c_char,
    len: usize,
) -> usize {
    if seq.is_null() || out.is_null() || len == 0 {
        return 0;
    }
    let Some((state, _, _, _)) = serving() else {
        return 0;
    };
    // SAFETY: the caller's contract above.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len) };
    let (next, written) = next_call_audio(state.call_audio.after(after), after, out);
    // SAFETY: the caller's contract above.
    unsafe { seq.write(next) };
    written
}

/// The token Ratspeak Core's app presents this run, 64 hex digits and a
/// NUL; 0 when no host serves or `len` is short.
///
/// # Safety
/// `out` is NULL or valid for writes of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_app_token(out: *mut c_char, len: usize) -> usize {
    if out.is_null() || len == 0 {
        return 0;
    }
    let Some((_, server, _, _)) = serving() else {
        return 0;
    };
    // SAFETY: the caller's contract above.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len) };
    clients::write_token(&server, out)
}

/// The app's `action` on the posted alert `alert_id`; only "decline" asks the
/// host for anything. Waits for the host; call it from the tunnel's own queue.
///
/// # Safety
/// Each argument is NULL or a NUL-terminated string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ratspeak_host_ios_alert_action(
    alert_id: *const c_char,
    action: *const c_char,
) -> i32 {
    // SAFETY: the caller's contract above.
    let (Some(alert_id), Some(action)) = (unsafe { (text(alert_id), text(action)) }) else {
        return -1;
    };
    let Some((_, server, runtime, _)) = serving() else {
        return -1;
    };
    clients::alert_action(&server, &runtime, &alert_id, &action)
}

/// The tunnel's host: its limits and profile at the App Group's socket, the
/// run's token for Ratspeak Core, and alerts for apps through the tunnel.
fn run_host(data_root: PathBuf, socket_path: PathBuf, version: String, stop: &Stop) {
    let first = Instant::now();
    loop {
        let Some(stopped) = stop.arm() else {
            return set_phase(Phase::Stopped, None);
        };
        let outcome = run_once(
            data_root.clone(),
            socket_path.clone(),
            version.clone(),
            stopped,
        );
        // Ratspeak's offline host holds the profile until it hears the yield.
        if outcome == Outcome::Failed(embedded::Failure::ProfileBusy)
            && let Some(wait) = busy_retry(first.elapsed())
        {
            if stop.wait(wait) {
                return set_phase(Phase::Stopped, None);
            }
            continue;
        }
        match outcome {
            Outcome::ClientStop => set_phase(Phase::Stopped, Some(Failure::ClientStop)),
            Outcome::Stopped => set_phase(Phase::Stopped, None),
            Outcome::Failed(failure) => set_phase(Phase::Failed, Some(failed(failure))),
        }
        return;
    }
}

fn run_once(
    data_root: PathBuf,
    socket_path: PathBuf,
    version: String,
    stopped: oneshot::Receiver<()>,
) -> Outcome {
    let options = HostOptions {
        trust: ClientTrust::AppToken,
        alert_sink: Some(Arc::new(TunnelAlerts)),
        profile: Profile::PacketTunnel,
        adopt_handover: true,
        // Ratspeak Core owns the profile; the Move was the person's choice.
        adopt_legacy: true,
        keystore: ratspeak_host::KeystoreChoice::for_apps(),
        ..HostOptions::at(Endpoint::Socket(socket_path))
    };
    let limits = HostLimits::phone_extension();
    embedded::run_host(data_root, version, limits, options, stopped, |serving| {
        let up = serving.is_some();
        set_serving(serving);
        if up {
            set_phase(Phase::Serving, None);
        }
    })
}

/// Before a passcode check that does not fit is refused.
fn release_memory() {
    if let Some((_, server, _, _)) = serving() {
        server.release_memory_now();
    }
}

fn failed(failure: embedded::Failure) -> Failure {
    match failure {
        embedded::Failure::Storage => Failure::Storage,
        embedded::Failure::ProfileBusy => Failure::ProfileBusy,
        embedded::Failure::NewerSchema => Failure::NewerSchema,
        embedded::Failure::SocketPath => Failure::SocketPath,
        embedded::Failure::NoSpace { .. } => Failure::NoSpace,
        embedded::Failure::AdoptionFailed => Failure::AdoptionFailed,
        embedded::Failure::LegacyProfile => Failure::LegacyProfile,
        embedded::Failure::KeyLost => Failure::KeyLost,
        embedded::Failure::PasscodeNeeded => Failure::PasscodeNeeded,
        embedded::Failure::KeystoreUnavailable => Failure::KeystoreUnavailable,
        // Only an offline host asks for the exact schema; the tunnel never does.
        embedded::Failure::SchemaMismatch => Failure::Storage,
    }
}

fn set_phase(phase: Phase, failure: Option<Failure>) {
    FAILURE.store(
        failure.map_or(0, |failure| failure as u8),
        Ordering::Release,
    );
    PHASE.store(phase as i32, Ordering::Release);
}

fn set_serving(serving: Option<Serving>) {
    crate::bridge::attach(
        serving
            .as_ref()
            .and_then(|serving| serving.state.upgrade())
            .as_ref(),
    );
    if let Ok(mut slot) = SERVING.write() {
        *slot = serving;
    }
}

fn serving() -> Option<(Arc<AppState>, Arc<Server>, Handle, HostLimits)> {
    let slot = SERVING.read().ok()?;
    let serving = slot.as_ref()?;
    Some((
        serving.state.upgrade()?,
        serving.server.upgrade()?,
        serving.runtime.clone(),
        serving.limits,
    ))
}

/// Read on the tunnel's own thread, never a runtime thread. A busy lock, or
/// tables not counted within `TABLES_WAIT`, reads as unknown.
fn counters(state: &AppState, server: &Server, runtime: &Handle, limits: &HostLimits) -> Counters {
    let destinations = state
        .lxmf
        .try_lock()
        .ok()
        .and_then(|lxmf| lxmf.as_ref().map(|manager| manager.known_identities.len()));
    let mut counters = Counters {
        destinations,
        clients: server
            .clients()
            .iter()
            .filter(|client| client.attached)
            .count(),
        db: Some(db_load(&state.db)),
        workers: Some(runtime.metrics().num_workers()),
        max_blocking: limits.max_blocking_threads,
        bridge: Some(state.bridge.tunnel().diagnostics()),
        ..Counters::default()
    };
    if let Ok(stats) = state.last_stats.try_read()
        && let Some(stats) = stats.as_ref()
    {
        let interfaces = &stats.interface_stats.interfaces;
        counters.paths = Some(stats.path_table_total);
        counters.announce_queue =
            Some(interfaces.iter().filter_map(|row| row.announce_queue).sum());
        counters.held_announces = Some(interfaces.iter().map(|row| row.held_announces).sum());
        counters.interfaces_online = Some(interfaces.iter().filter(|row| row.online).count());
        counters.stats_at = Some(stats.timestamp);
    }
    let tables = runtime.block_on(async {
        tokio::time::timeout(TABLES_WAIT, ratspeak_host::rns::table_sizes(state))
            .await
            .ok()
            .flatten()
    });
    if let Some(tables) = tables {
        counters.hashlist = Some(tables.packet_hashlist);
        counters.hashlist_max = Some(tables.packet_hashlist_max);
        counters.paths = Some(tables.path_table);
        counters.announce_table = Some(tables.announce_table);
        counters.held_announces = Some(tables.held_announces as u64);
        counters.links = Some(tables.link_table);
    }
    counters
}

fn db_load(pool: &ratspeak_host::db::DbPool) -> DbLoad {
    let load = ratspeak_host::db::pool_load(pool);
    DbLoad {
        max: load.max,
        in_use: load.in_use,
        idle: load.idle,
        checkouts: load.checkouts,
        waits: load.waits,
        timeouts: load.timeouts,
        wait_ms_max: load.wait_ms_max,
        wait_ms_total: load.wait_ms_total,
    }
}

/// # Safety
/// `value` is NULL or a NUL-terminated string valid for this call.
unsafe fn text(value: *const c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }
    // SAFETY: the caller's contract above.
    unsafe { CStr::from_ptr(value) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

fn absolute(path: Option<String>) -> Option<PathBuf> {
    path.map(PathBuf::from).filter(|path| path.is_absolute())
}
