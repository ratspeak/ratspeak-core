//! A host its process runs on a thread of its own: Ratspeak Core's iOS
//! packet tunnel, and standalone Ratspeak's in-process host. [`run_host`]
//! builds the runtime from the limits, serves until told to stop or a client
//! stops it, then shuts the runtime down and gives the profile's owner lock
//! back, so another process can take the profile. [`EmbeddedHost`] runs it and
//! hands its app connections in as the messenger, with no socket anywhere.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::db::adoption::AdoptionError;
use crate::host::{
    Host, HostError, HostOptions, KeyFailure, adoption_failure, is_endpoint_too_long,
    is_legacy_profile, is_newer_schema, is_profile_busy, key_failure,
};
use crate::limits::HostLimits;
use crate::memory::MemoryPressure;
use crate::server::Server;
use crate::state::AppState;

/// How long a stop waits for the host.
pub const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a stopped host's state may take to go before its lock is kept.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// The serving host, held weakly so a stopped one is freed.
#[derive(Clone)]
pub struct Serving {
    pub state: Weak<AppState>,
    pub server: Weak<Server>,
    pub runtime: Handle,
    pub limits: HostLimits,
}

/// Why a host did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Storage,
    ProfileBusy,
    NewerSchema,
    SocketPath,
    /// The one-time update of a 1.x profile needs `short_by` more bytes; the
    /// 1.x data is unchanged.
    NoSpace {
        short_by: Option<u64>,
    },
    /// The one-time update did not finish; the 1.x data is unchanged.
    AdoptionFailed,
    /// 1.x data this host was not asked to adopt, left untouched.
    LegacyProfile,
    /// An encrypted profile this device has no key for.
    KeyLost,
    /// Its passcode was not typed since the device started.
    PasscodeNeeded,
    /// The device's keystore did not answer; a later start may work.
    KeystoreUnavailable,
    /// A schema not exactly this build's, under `exact_schema`, left untouched.
    SchemaMismatch,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Stopped,
    /// A client asked the host to stop.
    ClientStop,
    Failed(Failure),
}

/// Run a host on this thread until `stopped` fires or a client stops it.
/// `serving` hears of it once it serves, and `None` before it stops.
pub fn run_host(
    data_root: PathBuf,
    version: String,
    limits: HostLimits,
    options: HostOptions,
    stopped: oneshot::Receiver<()>,
    mut serving: impl FnMut(Option<Serving>),
) -> Outcome {
    let Ok(runtime) = limits.runtime() else {
        return Outcome::Failed(Failure::Storage);
    };
    let mut state = Weak::new();
    let outcome = runtime.block_on(async {
        let host = Host::start_with_options(data_root.clone(), version, limits, options)
            .await
            .map_err(|error| failure(&error))?;
        state = Arc::downgrade(&host.state);
        serving(Some(Serving {
            state: Arc::downgrade(&host.state),
            server: Arc::downgrade(&host.server),
            runtime: Handle::current(),
            limits,
        }));
        // A client's stop request ends the host too, as it ends `ratspeakd`.
        let requested = tokio::select! {
            _ = stopped => false,
            _ = host.server.shutdown_requested() => true,
        };
        serving(None);
        host.stop().await;
        Ok(requested)
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    release_once_gone(&data_root, &state);
    match outcome {
        Ok(true) => Outcome::ClientStop,
        Ok(false) => Outcome::Stopped,
        Err(failure) => Outcome::Failed(failure),
    }
}

/// Give back the owner lock of a host that overran its stop: an app about to
/// be suspended must hold no lock in a shared container (0xdead10cc), and
/// SQLite's WAL recovers what its stuck write left.
pub fn abandon_profile(data_root: &Path) {
    tracing::warn!(reason = "stop_overran", "giving the profile's lock back");
    ratspeak_runtime::owner_lock::release_owner_lock(data_root);
}

/// The owner lock goes only once nothing holds the profile open; a state some
/// stray thread still holds keeps it until the process ends.
pub fn release_once_gone(data_root: &Path, state: &Weak<AppState>) {
    let deadline = Instant::now() + RELEASE_WAIT;
    while state.strong_count() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if state.strong_count() == 0 {
        ratspeak_runtime::owner_lock::release_owner_lock(data_root);
    } else {
        tracing::warn!(
            reason = "state_alive",
            "the host's state outlived its run; its profile stays locked"
        );
    }
}

fn failure(error: &HostError) -> Failure {
    if let Some(adoption) = adoption_failure(error) {
        return match adoption {
            AdoptionError::NoSpace { .. } => Failure::NoSpace {
                short_by: adoption.short_by(),
            },
            AdoptionError::Failed { .. } => Failure::AdoptionFailed,
        };
    }
    if let Some(key) = key_failure(error) {
        return match key {
            KeyFailure::Lost => Failure::KeyLost,
            KeyFailure::PasscodeNeeded => Failure::PasscodeNeeded,
            KeyFailure::KeystoreUnavailable => Failure::KeystoreUnavailable,
        };
    }
    if crate::host::is_schema_mismatch(error) {
        Failure::SchemaMismatch
    } else if is_legacy_profile(error) {
        Failure::LegacyProfile
    } else if is_profile_busy(error) {
        Failure::ProfileBusy
    } else if is_newer_schema(error) {
        Failure::NewerSchema
    } else if is_endpoint_too_long(error) {
        Failure::SocketPath
    } else {
        Failure::Storage
    }
}

/// Where an [`EmbeddedHost`] is in its run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Serving,
    Ended(Outcome),
}

struct Shared {
    phase: Mutex<Phase>,
    changed: Condvar,
    serving: RwLock<Option<Serving>>,
}

impl Shared {
    fn set(&self, phase: Phase) {
        *self.phase.lock().unwrap_or_else(|error| error.into_inner()) = phase;
        self.changed.notify_all();
    }

    fn server(&self) -> Option<Arc<Server>> {
        self.serving
            .read()
            .ok()?
            .as_ref()
            .and_then(|serving| serving.server.upgrade())
    }
}

/// The most recently started embedded host, for the process's handoff
/// connector.
static CURRENT: RwLock<Weak<Shared>> = RwLock::new(Weak::new());

/// A host on a thread of its own, reached through connections it adopts as
/// the messenger's.
pub struct EmbeddedHost {
    shared: Arc<Shared>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EmbeddedHost {
    /// Start serving `data_root`; [`Self::wait`] tells how the start went.
    pub fn start(
        data_root: PathBuf,
        version: impl Into<String>,
        limits: HostLimits,
        options: HostOptions,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            phase: Mutex::new(Phase::Starting),
            changed: Condvar::new(),
            serving: RwLock::new(None),
        });
        let (stop, stopped) = oneshot::channel();
        let run = Arc::clone(&shared);
        let version = version.into();
        let thread = std::thread::Builder::new()
            .name("ratspeak-host".into())
            .spawn(move || {
                let outcome = run_host(data_root, version, limits, options, stopped, |serving| {
                    let up = serving.is_some();
                    if let Ok(mut slot) = run.serving.write() {
                        *slot = serving;
                    }
                    if up {
                        run.set(Phase::Serving);
                    }
                });
                run.set(Phase::Ended(outcome));
            })?;
        if let Ok(mut current) = CURRENT.write() {
            *current = Arc::downgrade(&shared);
        }
        Ok(Self {
            shared,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub fn phase(&self) -> Phase {
        *self
            .shared
            .phase
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Wait up to `timeout` for the host to serve or end; the phase then.
    pub fn wait(&self, timeout: Duration) -> Phase {
        let phase = self
            .shared
            .phase
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (phase, _) = self
            .shared
            .changed
            .wait_timeout_while(phase, timeout, |phase| *phase == Phase::Starting)
            .unwrap_or_else(|error| error.into_inner());
        *phase
    }

    /// One end of a fresh socket pair, whose other end the host serves as
    /// the messenger.
    #[cfg(unix)]
    pub fn connect(&self) -> io::Result<std::os::unix::net::UnixStream> {
        connect_to(&self.shared)
    }

    /// The serving host, while it serves.
    pub fn serving(&self) -> Option<Serving> {
        self.shared.serving.read().ok()?.clone()
    }

    /// [`Server::memory_pressure`]; any thread, never waits.
    pub fn memory_pressure(&self, pressure: MemoryPressure) {
        if let Some(server) = self.shared.server() {
            server.memory_pressure(pressure);
        }
    }

    /// Stop the host and wait for it within [`STOP_WAIT`]; `None` when it
    /// did not stop in time.
    pub fn stop(self) -> Option<Outcome> {
        self.stop_within(STOP_WAIT)
    }

    /// [`Self::stop`] within `wait`: an app about to be suspended cannot wait
    /// as long.
    pub fn stop_within(mut self, wait: Duration) -> Option<Outcome> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let thread = self.thread.take()?;
        let deadline = Instant::now() + wait;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !thread.is_finished() {
            tracing::warn!(
                reason = "host_stop_timeout",
                "the host did not stop in time"
            );
            return None;
        }
        let _ = thread.join();
        match self.phase() {
            Phase::Ended(outcome) => Some(outcome),
            Phase::Starting | Phase::Serving => None,
        }
    }
}

impl Drop for EmbeddedHost {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

#[cfg(unix)]
fn connect_to(shared: &Shared) -> io::Result<std::os::unix::net::UnixStream> {
    let server = shared
        .server()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the host is not serving"))?;
    let (host_end, app_end) = std::os::unix::net::UnixStream::pair()?;
    server.adopt(host_end, ratspeak_ipc::ClientKind::Messenger)?;
    Ok(app_end)
}

/// A handoff connector (`ratspeak_ipc::transport::set_handoff_connector`)
/// that reaches the process's most recently started [`EmbeddedHost`], as the
/// messenger.
#[cfg(unix)]
pub fn connector() -> ratspeak_ipc::transport::HandoffConnector {
    Box::new(|| {
        let shared = CURRENT
            .read()
            .ok()
            .and_then(|current| current.upgrade())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no host is running"))?;
        connect_to(&shared).map(Into::into)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(error: impl std::error::Error + Send + Sync + 'static) -> HostError {
        Box::new(error)
    }

    #[test]
    fn a_failed_start_names_its_own_reason() {
        let no_space = boxed(AdoptionError::NoSpace {
            needed: 500,
            available: 200,
        });
        assert_eq!(
            failure(&no_space),
            Failure::NoSpace {
                short_by: Some(300)
            }
        );
        let failed = boxed(AdoptionError::Failed {
            stage: "check",
            reason: "counts differ".into(),
        });
        assert_eq!(failure(&failed), Failure::AdoptionFailed);
        assert_eq!(
            failure(&boxed(crate::db::LegacySchema { found: 54 })),
            Failure::LegacyProfile
        );
        // Wrapped in an I/O error, as storage init returns them.
        assert_eq!(
            failure(&boxed(io::Error::other(crate::db::LegacySchema {
                found: 53
            }))),
            Failure::LegacyProfile
        );
        assert_eq!(
            failure(&boxed(crate::db::NewerSchema {
                found: 101,
                supported: 100
            })),
            Failure::NewerSchema
        );
        assert_eq!(
            failure(&boxed(io::Error::from(io::ErrorKind::ResourceBusy))),
            Failure::ProfileBusy
        );
        assert_eq!(
            failure(&boxed(io::Error::from(io::ErrorKind::PermissionDenied))),
            Failure::Storage
        );
    }
}
