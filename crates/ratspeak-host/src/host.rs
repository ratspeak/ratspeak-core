//! Host lifecycle: storage under the profile owner lock, the runtime, then the
//! IPC endpoint. One host per profile; a second start fails with `ResourceBusy`.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(unix)]
use ratspeak_ipc::ClientKind;
use ratspeak_ipc::Endpoint;
use ratspeak_ipc::transport::Listener;
use ratspeak_vault::profile_key::ProfileKeyError;

use crate::events::EventBus;
use crate::limits::HostLimits;
use crate::protect::Unprotected;
pub use crate::server::ClientTrust;
use crate::server::{self, Server};
use crate::state::AppState;

pub type HostError = Box<dyn std::error::Error + Send + Sync>;

pub struct Host {
    pub state: Arc<AppState>,
    pub server: Arc<Server>,
    endpoint: Endpoint,
    serving: Option<tokio::task::JoinHandle<()>>,
    #[cfg(feature = "web-gateway")]
    gateway: Option<crate::web_gateway::GatewayTask>,
    root: PathBuf,
    limits: HostLimits,
    sealing: Option<Sealing>,
}

/// Files from before the profile was encrypted being sealed, on a thread of
/// its own while the host serves.
struct Sealing {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Sealing {
    /// Between files, so what an app asks for comes first.
    const PAUSE: Duration = Duration::from_millis(5);

    fn start(root: PathBuf) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("seal-files".into())
            .spawn(move || {
                crate::protect::seal_files(&root, &|| {
                    std::thread::sleep(Self::PAUSE);
                    !stopping.load(Ordering::Relaxed)
                });
            })
            .ok()?;
        Some(Self { stop, thread })
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let joined = tokio::task::spawn_blocking(move || self.thread.join());
        let _ = tokio::time::timeout(Duration::from_secs(5), joined).await;
    }
}

/// How a host serves its apps.
#[derive(Clone, Default)]
pub struct HostOptions {
    /// Where apps connect. `None` opens no listener and leaves no socket
    /// file: apps reach the host only through connections handed to
    /// [`Host::adopt`].
    pub endpoint: Option<Endpoint>,
    /// What Ratspeak Core and the CLI prove when they connect.
    pub trust: ClientTrust,
    /// Where alerts apps registered for are shown; `None` shows none.
    pub alert_sink: Option<Arc<dyn crate::client_alerts::AlertSink>>,
    /// What the host may run where it runs; the platform's unless set.
    pub profile: crate::profile::Profile,
    /// Take a profile standalone Ratspeak staged here, whole, when this
    /// profile has no identity (iOS: [`crate::profile_move`]).
    pub adopt_handover: bool,
    /// Adopt a Ratspeak 1.x profile once ([`crate::db::adoption`]). Only
    /// Ratspeak Core's own hosts set it, and a terminal app's after the person
    /// agreed; without it such a profile is refused untouched
    /// ([`is_legacy_profile`]).
    pub adopt_legacy: bool,
    /// Open only a profile whose stored schema is exactly this build's, and
    /// leave any other untouched ([`SchemaMismatch`]): the offline host.
    pub exact_schema: bool,
    /// Where a profile's first key puts its device secret. The apps' hosts
    /// name the device's keystore.
    pub keystore: crate::KeystoreChoice,
}

/// A profile whose schema is not exactly this build's, refused untouched
/// under [`HostOptions::exact_schema`]; `None` without a database.
#[derive(Debug)]
pub struct SchemaMismatch {
    pub found: Option<i64>,
}

impl std::fmt::Display for SchemaMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.found {
            Some(found) => write!(
                formatter,
                "the profile's schema {found} is not this build's {}",
                crate::db::adoption::CURRENT_SCHEMA
            ),
            None => formatter.write_str("the profile has no database"),
        }
    }
}

impl std::error::Error for SchemaMismatch {}

/// True when `error` is [`SchemaMismatch`].
pub fn is_schema_mismatch(error: &HostError) -> bool {
    error.is::<SchemaMismatch>()
}

impl HostOptions {
    /// Listening at `endpoint`.
    pub fn at(endpoint: Endpoint) -> Self {
        Self {
            endpoint: Some(endpoint),
            ..Self::default()
        }
    }
}

/// Profiles hosted by this process. The owner lock is re-entrant within a
/// process (Android may rerun startup), so it cannot stop a second host here.
fn hosted() -> &'static Mutex<HashSet<PathBuf>> {
    static HOSTED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    HOSTED.get_or_init(Mutex::default)
}

fn claim(root: &Path) -> io::Result<PathBuf> {
    let root = std::path::absolute(root)?;
    let mut hosted = hosted().lock().unwrap_or_else(|error| error.into_inner());
    if !hosted.insert(root.clone()) {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "this process already hosts the profile",
        ));
    }
    Ok(root)
}

/// The profile directory, created if needed and closed to other users.
fn private_root(root: &Path) -> io::Result<()> {
    std::fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn release(root: &Path) {
    hosted()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(root);
}

/// Browser access's certificates, at the top of the data root.
pub(crate) const BROWSER_ACCESS_DIR: &str = "browser-access";

/// Every entry a host may keep at the top of its data root: what moving a
/// profile to another data root moves. The owner lock, its records
/// ([`ratspeak_ipc::owner`]) and the socket stay.
pub const PROFILE_ENTRIES: [&str; 4] = {
    let [app, ready, witness] = ratspeak_runtime::lxmf::STORAGE_ROOT_ENTRIES;
    [app, ready, witness, BROWSER_ACCESS_DIR]
};

/// The [`PROFILE_ENTRIES`] present under `data_root`.
pub fn profile_entries(data_root: &Path) -> io::Result<Vec<&'static str>> {
    let mut present = Vec::new();
    for name in PROFILE_ENTRIES {
        match std::fs::symlink_metadata(data_root.join(name)) {
            Ok(_) => present.push(name),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(present)
}

/// True when `error` means another host already owns the profile.
pub fn is_profile_busy(error: &HostError) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::ResourceBusy)
}

/// True when no local socket path for the profile fits the system's limit.
pub fn is_endpoint_too_long(error: &HostError) -> bool {
    error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
        .is_some_and(|inner| inner.is::<ratspeak_ipc::EndpointTooLong>())
}

/// True when `error` means the profile is Ratspeak 1.x data, which this host
/// was not asked to adopt.
pub fn is_legacy_profile(error: &HostError) -> bool {
    legacy_schema(error).is_some()
}

fn legacy_schema(error: &HostError) -> Option<i64> {
    use crate::db::LegacySchema;
    error
        .downcast_ref::<LegacySchema>()
        .or_else(|| {
            error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .and_then(|inner| inner.downcast_ref::<LegacySchema>())
        })
        .map(|legacy| legacy.found)
}

/// The adoption that failed, when `error` is one; the 1.x data is unchanged.
pub fn adoption_failure(error: &HostError) -> Option<&crate::db::adoption::AdoptionError> {
    error.downcast_ref()
}

/// What a launcher shows for a host that could not open the profile, when
/// it is one of the profile's own reasons.
pub fn failure_record(error: &HostError) -> Option<ratspeak_ipc::owner::FailureRecord> {
    use ratspeak_ipc::owner::FailureRecord;
    let record = |reason: &str| FailureRecord {
        reason: reason.into(),
        schema: None,
        short_by: None,
        detail: None,
    };
    if let Some(found) = legacy_schema(error) {
        return Some(FailureRecord {
            schema: Some(found),
            ..record("legacy_profile")
        });
    }
    if let Some(failure) = adoption_failure(error) {
        return Some(FailureRecord {
            short_by: failure.short_by(),
            detail: Some(failure.to_string()),
            ..record(failure.reason())
        });
    }
    if let Some(failure) = key_failure(error) {
        return Some(record(failure.reason()));
    }
    if key_error(error).is_some() {
        return Some(record("newer_schema"));
    }
    let newer = error.downcast_ref::<crate::db::NewerSchema>().or_else(|| {
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<crate::db::NewerSchema>())
    });
    newer.map(|newer| FailureRecord {
        schema: Some(newer.found),
        ..record("newer_schema")
    })
}

/// Why a start failed, for its record, the log and Copy details: the step,
/// the error's kind, the profile's schema and identity counts, the build,
/// and the message with the profile's location cut to relative paths. It
/// never holds keys, passphrases or content, and never an absolute path.
pub fn failure_detail(error: &HostError, data_root: &Path, stage: &str, version: &str) -> String {
    let kind = error
        .downcast_ref::<io::Error>()
        .map_or_else(|| "other".to_owned(), |error| format!("{:?}", error.kind()));
    let schema = crate::db::adoption::stored_schema(data_root)
        .ok()
        .flatten()
        .map_or_else(|| "none".to_owned(), |schema| schema.to_string());
    let (mut marked, mut folders) = (0usize, 0usize);
    for entry in std::fs::read_dir(data_root.join(".ratspeak/identities"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".namespace-ready") {
            marked += 1;
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            folders += 1;
        }
    }
    let message = scrub_paths(&error.to_string(), data_root);
    let detail = format!(
        "stage={stage} kind={kind} schema={schema} identities={marked} folders={folders} \
         version={version} os={}: {message}",
        std::env::consts::OS
    );
    detail.chars().take(600).collect()
}

/// `text` with the profile's location removed, any other absolute path
/// hidden, no attachment's name, and identity hashes cut to 8 digits.
fn scrub_paths(text: &str, data_root: &Path) -> String {
    let mut text = text.to_owned();
    let roots = [Some(data_root.to_path_buf()), data_root.canonicalize().ok()];
    for root in roots.iter().flatten() {
        let root = root.to_string_lossy();
        if !root.is_empty() {
            text = text.replace(&format!("{root}/"), "").replace(&*root, ".");
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        if text[at..].starts_with("/files/") {
            out.push_str("/files/<file>");
            at = path_end(&text, at + "/files/".len());
        } else if absolute_at(&text, at) {
            out.push_str("<path>");
            at = path_end(&text, at);
        } else {
            out.push(c);
            at += c.len_utf8();
        }
    }
    shorten_hashes(&out)
}

/// An absolute path, Unix or Windows, starts at `at`.
fn absolute_at(text: &str, at: usize) -> bool {
    let after_boundary = text[..at]
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | '='));
    let rest = &text.as_bytes()[at..];
    let drive = rest.len() >= 3
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && matches!(rest[2], b'\\' | b'/');
    after_boundary && (rest.first() == Some(&b'/') || rest.starts_with(b"\\\\") || drive)
}

/// Where a path from `at` ends, spaces and all: at a closing quote or
/// bracket, before " (" or ": ", or at the end.
fn path_end(text: &str, at: usize) -> usize {
    text[at..]
        .char_indices()
        .find(|&(index, c)| {
            let rest = &text[at + index..];
            matches!(c, '"' | '\'' | ')' | ']') || rest.starts_with(" (") || rest.starts_with(": ")
        })
        .map_or(text.len(), |(index, _)| at + index)
}

/// Runs of 32 or more hex digits (identity and destination hashes) cut to 8.
fn shorten_hashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        out.push_str(if run.len() >= 32 { &run[..8] } else { run });
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_hexdigit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The owner record of a host that holds `root`: written right after the lock,
/// rewritten as it moves on, removed when it stops.
struct OwnerNote {
    root: PathBuf,
    record: ratspeak_ipc::owner::OwnerRecord,
}

impl OwnerNote {
    fn new(root: &Path, version: &str) -> Self {
        let app = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "ratspeak-host".into());
        let note = Self {
            root: root.to_path_buf(),
            record: ratspeak_ipc::owner::OwnerRecord {
                app,
                version: version.into(),
                pid: std::process::id(),
                phase: ratspeak_ipc::owner::Phase::Starting,
                stage: None,
                bytes: None,
            },
        };
        note.write();
        note
    }

    fn write(&self) {
        if let Err(error) = ratspeak_ipc::owner::write_owner(&self.root, &self.record) {
            tracing::warn!(
                reason = "owner_record_not_written",
                kind = ?error.kind(),
                "could not write the owner record"
            );
        }
    }

    fn phase(
        &mut self,
        phase: ratspeak_ipc::owner::Phase,
        stage: Option<&str>,
        bytes: Option<u64>,
    ) {
        self.record.phase = phase;
        self.record.stage = stage.map(str::to_owned);
        self.record.bytes = bytes;
        self.write();
    }
}

/// Adopt a 1.x profile when allowed, else refuse it; nothing to do otherwise.
/// Runs under the owner lock, before storage init touches anything.
async fn adopt_if_legacy(
    root: &Path,
    allowed: bool,
    note: &mut OwnerNote,
) -> Result<(), HostError> {
    let probe = root.to_path_buf();
    let found = tokio::task::spawn_blocking(move || crate::db::adoption::legacy_schema(&probe))
        .await
        .map_err(|_| io::Error::other("the profile check panicked"))??;
    let Some(found) = found else {
        return Ok(());
    };
    if !allowed {
        return Err(Box::new(crate::db::LegacySchema { found }));
    }
    note.phase(ratspeak_ipc::owner::Phase::Adopting, Some("copy"), None);
    let (stages, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let adopting = root.to_path_buf();
    let work = tokio::task::spawn_blocking(move || {
        crate::db::adoption::adopt(&adopting, &mut |stage| {
            let _ = stages.send(stage);
        })
    });
    while let Some(stage) = heard.recv().await {
        let bytes = match stage {
            crate::db::adoption::Stage::Copy { bytes } => Some(bytes),
            _ => note.record.bytes,
        };
        note.phase(
            ratspeak_ipc::owner::Phase::Adopting,
            Some(stage.name()),
            bytes,
        );
    }
    work.await
        .map_err(|_| io::Error::other("the adoption task panicked"))??;
    Ok(())
}

/// Encrypt what is still plain; a profile that cannot be is served as it is,
/// with why.
async fn protect(
    root: &Path,
    keystore: crate::KeystoreChoice,
    note: &mut OwnerNote,
) -> Result<Option<Unprotected>, HostError> {
    let (sizes, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let root = root.to_path_buf();
    let work = tokio::task::spawn_blocking(move || {
        ratspeak_runtime::lxmf::initialize_storage_namespace(&root)?;
        let done = crate::protect::protect(&root, keystore, &mut |bytes| {
            let _ = sizes.send(bytes);
        });
        let why = done.err();
        if let Some(error) = &why {
            tracing::warn!(
                reason = error.reason(),
                "the profile is not encrypted; the next start tries again"
            );
        }
        Ok::<_, io::Error>(why)
    });
    while let Some(bytes) = heard.recv().await {
        // Not `Adopting`: apps from before this describe that as a move from 1.x.
        note.phase(
            ratspeak_ipc::owner::Phase::Starting,
            Some("encrypt"),
            Some(bytes),
        );
    }
    let why = work
        .await
        .map_err(|_| io::Error::other("the encryption task panicked"))??;
    Ok(why)
}

/// Why an encrypted profile did not open here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFailure {
    /// This device has no key for it: only `recovery::recover` opens it.
    Lost,
    /// It has a passcode nobody typed since the device started:
    /// `recovery::unlock` opens it.
    PasscodeNeeded,
    /// The device's keystore did not answer; a later start may work.
    KeystoreUnavailable,
}

impl KeyFailure {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Lost => "key_lost",
            Self::PasscodeNeeded => "passcode_needed",
            Self::KeystoreUnavailable => "keystore_unavailable",
        }
    }
}

pub fn key_failure(error: &HostError) -> Option<KeyFailure> {
    match key_error(error)? {
        ProfileKeyError::Newer(_) => None,
        ProfileKeyError::PasscodeNeeded => Some(KeyFailure::PasscodeNeeded),
        ProfileKeyError::KeystoreUnavailable(_) => Some(KeyFailure::KeystoreUnavailable),
        _ => Some(KeyFailure::Lost),
    }
}

fn key_error(error: &HostError) -> Option<&ProfileKeyError> {
    crate::db::cipher::key_error(error.as_ref())
}

/// True when `error` means the profile's database was written by a newer
/// Ratspeak Core, which this build refuses before writing anything.
pub fn is_newer_schema(error: &HostError) -> bool {
    use crate::db::NewerSchema;
    matches!(key_error(error), Some(ProfileKeyError::Newer(_)))
        || error.is::<NewerSchema>()
        || error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(|inner| inner.is::<NewerSchema>())
}

impl Host {
    /// [`Self::start_with`] the desktop's limits.
    pub async fn start(
        data_root: PathBuf,
        host_version: impl Into<String>,
    ) -> Result<Self, HostError> {
        Self::start_with(data_root, host_version, HostLimits::desktop()).await
    }

    /// Serve `data_root` within `limits`, on a runtime built from them
    /// ([`HostLimits::runtime`]).
    pub async fn start_with(
        data_root: PathBuf,
        host_version: impl Into<String>,
        limits: HostLimits,
    ) -> Result<Self, HostError> {
        let endpoint = Endpoint::for_data_root(&data_root);
        Self::start_with_options(data_root, host_version, limits, HostOptions::at(endpoint)).await
    }

    /// As [`Self::start_with`], listening at `endpoint` instead of the data
    /// root's own: iOS apps reach a short socket in the App Group container.
    pub async fn start_at(
        data_root: PathBuf,
        endpoint: Endpoint,
        host_version: impl Into<String>,
        limits: HostLimits,
    ) -> Result<Self, HostError> {
        Self::start_with_options(data_root, host_version, limits, HostOptions::at(endpoint)).await
    }

    /// Serve `data_root` within `limits` as `options` say.
    pub async fn start_with_options(
        data_root: PathBuf,
        host_version: impl Into<String>,
        limits: HostLimits,
        options: HostOptions,
    ) -> Result<Self, HostError> {
        // Without a listener, apps arrive only as handed-over connections.
        #[cfg(unix)]
        let endpoint = options.endpoint.clone().unwrap_or(Endpoint::Handoff);
        #[cfg(not(unix))]
        let endpoint = options.endpoint.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "a host without a listener needs handed-over connections",
            )
        })?;
        let root = claim(&data_root)?;
        match Self::launch(data_root, options, host_version.into(), &limits).await {
            Ok((state, server, serving)) => {
                let sealing = (!state.profile().is_offline())
                    .then(|| Sealing::start(root.clone()))
                    .flatten();
                #[cfg(feature = "web-gateway")]
                let gateway = ratspeak_runtime::browser_access::OFFERED.then(|| {
                    crate::web_gateway::GatewayTask::spawn(
                        state.clone(),
                        server.event_bus(),
                        server.clone(),
                    )
                });
                Ok(Self {
                    state,
                    server,
                    endpoint,
                    serving,
                    #[cfg(feature = "web-gateway")]
                    gateway,
                    sealing,
                    root,
                    limits,
                })
            }
            Err(error) => {
                release(&root);
                Err(error)
            }
        }
    }

    async fn launch(
        data_root: PathBuf,
        options: HostOptions,
        host_version: String,
        limits: &HostLimits,
    ) -> Result<
        (
            Arc<AppState>,
            Arc<Server>,
            Option<tokio::task::JoinHandle<()>>,
        ),
        HostError,
    > {
        private_root(&data_root)?;
        // Refused before storage is touched: no app could ever reach this host.
        if let Some(endpoint) = &options.endpoint {
            endpoint.usable()?;
        }
        // Storage init takes the same lock again; the record says it is this host's.
        ratspeak_runtime::owner_lock::acquire_owner_lock(&data_root)?;
        let _ = ratspeak_ipc::owner::remove_failure(&data_root);
        if let Err(error) = crate::recovery::delete_abandoned(&data_root) {
            tracing::warn!(
                reason = "abandoned_profile_left",
                kind = ?error.kind(),
                "a deleted profile is not gone yet; the next start tries again"
            );
        }
        let mut note = OwnerNote::new(&data_root, &host_version);
        let version = host_version.clone();
        let mut stage = "start";
        let mut detail = None;
        match Self::open(
            &data_root,
            &options,
            host_version,
            limits,
            &mut note,
            (&mut stage, &mut detail),
        )
        .await
        {
            Ok(opened) => {
                let phase = if options.profile.is_offline() {
                    ratspeak_ipc::owner::Phase::Offline
                } else {
                    ratspeak_ipc::owner::Phase::Serving
                };
                note.phase(phase, None, None);
                Ok(opened)
            }
            Err(error) => {
                let detail =
                    detail.unwrap_or_else(|| failure_detail(&error, &data_root, stage, &version));
                // An offline host leaves an unclassified failure's profile exactly as it was.
                let record = match failure_record(&error) {
                    Some(record) => Some(ratspeak_ipc::owner::FailureRecord {
                        detail: Some(detail),
                        ..record
                    }),
                    None if options.profile.is_offline() => None,
                    None => Some(ratspeak_ipc::owner::FailureRecord {
                        reason: "storage".into(),
                        schema: None,
                        short_by: None,
                        detail: Some(detail),
                    }),
                };
                if let Some(record) = record
                    && let Err(write) = ratspeak_ipc::owner::write_failure(&data_root, &record)
                {
                    tracing::warn!(%write, "could not record why the host stopped");
                }
                let _ = ratspeak_ipc::owner::remove_owner(&data_root);
                Err(error)
            }
        }
    }

    async fn open(
        data_root: &Path,
        options: &HostOptions,
        host_version: String,
        limits: &HostLimits,
        note: &mut OwnerNote,
        // Where it got, and a failure's detail read before the profile it describes went back.
        (stage, detail): (&mut &'static str, &mut Option<String>),
    ) -> Result<
        (
            Arc<AppState>,
            Arc<Server>,
            Option<tokio::task::JoinHandle<()>>,
        ),
        HostError,
    > {
        let data_root = data_root.to_path_buf();
        let offline = options.profile.is_offline();
        *stage = "key";
        let keyed = data_root.clone();
        tokio::task::spawn_blocking(move || crate::protect::check(&keyed)).await??;
        *stage = "schema";
        if options.exact_schema {
            let probe = data_root.clone();
            let found = tokio::task::spawn_blocking(move || {
                crate::db::adoption::stored_schema(&probe).ok().flatten()
            })
            .await
            .map_err(|_| io::Error::other("the profile check panicked"))?;
            if found != Some(crate::db::adoption::CURRENT_SCHEMA) {
                return Err(Box::new(SchemaMismatch { found }));
            }
        }
        if offline {
            note.phase(ratspeak_ipc::owner::Phase::Offline, None, None);
        }
        let taken = if options.adopt_handover && !offline {
            *stage = "handover";
            let root = data_root.clone();
            tokio::task::spawn_blocking(move || crate::profile_move::adopt(&root)).await??
        } else {
            false
        };
        if taken {
            tracing::info!("took the profile Ratspeak handed over");
        }
        let bus = EventBus::with_limits(uuid::Uuid::new_v4().simple().to_string(), limits);
        // A profile handed over whole is adopted like one found in place.
        *stage = "adoption";
        let mut unprotected = None;
        let opened = match adopt_if_legacy(&data_root, options.adopt_legacy && !offline, note).await
        {
            Ok(()) => {
                *stage = "storage";
                let protected = if offline {
                    Ok(None)
                } else {
                    protect(&data_root, options.keystore, note).await
                };
                match protected {
                    Ok(why) => {
                        unprotected = why;
                        crate::init_core_as(data_root.clone(), bus.clone(), limits, options.profile)
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        let state = match opened {
            Ok(state) => state,
            // It stays here, unreceipted, for its recovery phrase to open.
            Err(error)
                if taken
                    && matches!(
                        key_failure(&error),
                        Some(KeyFailure::Lost | KeyFailure::PasscodeNeeded)
                    ) =>
            {
                return Err(error);
            }
            // Nothing runs on it yet: Ratspeak's offer stands, unreceipted.
            Err(error) if taken => {
                *detail = Some(failure_detail(&error, &data_root, stage, &host_version));
                let root = data_root.clone();
                match tokio::task::spawn_blocking(move || crate::profile_move::put_back(&root))
                    .await
                {
                    Ok(Ok(())) => tracing::warn!(
                        reason = "handover_put_back",
                        "the handed-over profile did not open; it waits in the stage"
                    ),
                    Ok(Err(put)) => tracing::error!(
                        reason = "handover_not_put_back",
                        kind = ?put.kind(),
                        "the handed-over profile did not open or go back to the stage"
                    ),
                    Err(_) => tracing::error!("the hand-over put-back task panicked"),
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let settling = data_root.clone();
        match tokio::task::spawn_blocking(move || {
            if offline {
                Ok(None)
            } else {
                crate::db::adoption::settle(&settling)
            }
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => tracing::warn!(
                reason = "adoption_not_settled",
                "could not settle the adoption's copy"
            ),
            Err(_) => tracing::warn!("the adoption settle task panicked"),
        }
        bus.attach(&state);
        *stage = "listener";
        // Bound only after storage init took the owner lock, so a leftover
        // socket from a dead host is safe to replace.
        let listener = match &options.endpoint {
            Some(endpoint) => Some(Listener::bind(endpoint).await?),
            None => None,
        };
        // Open and about to serve: only now may Ratspeak let its copy go.
        if taken {
            let root = data_root.clone();
            tokio::task::spawn_blocking(move || crate::profile_move::taken_whole(&root)).await??;
        }
        let server = Server::with_options(Arc::clone(&state), bus, host_version, limits, options);
        if let Ok(Some(on)) = crate::db::cipher::profile_encrypted(&data_root) {
            server.report_encryption(on, unprotected.as_ref());
        }
        let serving =
            listener.map(|listener| tokio::spawn(server::serve(Arc::clone(&server), listener)));
        if let Some(every) = limits.free_page_release {
            tokio::spawn(crate::memory::release_steadily(
                Arc::downgrade(&server),
                every,
            ));
        }
        Ok((state, server, serving))
    }

    /// Where apps connect: its socket or pipe, or [`Endpoint::Handoff`] for a
    /// host started without a listener.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn limits(&self) -> &HostLimits {
        &self.limits
    }

    /// The token Ratspeak Core and the CLI connect with, made for this run
    /// when started with [`ClientTrust::AppToken`].
    pub fn app_token(&self) -> Option<&ratspeak_api::Secret> {
        self.server.app_token()
    }

    /// [`Server::client_alert_action`]: what Ratspeak Core's tunnel runs
    /// for an alert's action.
    pub async fn client_alert_action(
        &self,
        alert_id: &str,
        decline: bool,
        seen: bool,
    ) -> Result<ratspeak_api::system::ClientAlertOutcome, ratspeak_ipc::ErrorBody> {
        self.server
            .client_alert_action(alert_id, decline, seen)
            .await
    }

    /// [`Server::memory_pressure`].
    pub fn memory_pressure(&self, pressure: crate::memory::MemoryPressure) {
        self.server.memory_pressure(pressure);
    }

    /// [`Server::adopt`]: serve a handed-over connection for `allowed` only.
    #[cfg(unix)]
    pub fn adopt(
        &self,
        stream: std::os::unix::net::UnixStream,
        allowed: ClientKind,
    ) -> io::Result<()> {
        self.server.adopt(stream, allowed)
    }

    /// Close the endpoint, then stop the runtime in the order the app shell
    /// used at exit.
    pub async fn stop(self) {
        self.server.request_shutdown();
        #[cfg(feature = "web-gateway")]
        if let Some(gateway) = self.gateway {
            gateway.join().await;
        }
        if let Some(serving) = self.serving {
            let _ = serving.await;
        }
        if let Some(sealing) = self.sealing {
            sealing.stop().await;
        }
        let state = self.state;
        state.keep_app_lock_seen();
        // The offline host ran no runtime: stopping is the pool and the lock.
        if state.profile().is_offline() {
            let _ = ratspeak_ipc::owner::remove_owner(&self.root);
            release(&self.root);
            return;
        }
        let shutdown = async {
            let _identity_lifecycle = state.identity_switch_lock.lock().await;
            crate::shutdown_rns_lxmf(&state).await?;
            let _activity_control = state.activity_control_lock.lock().await;
            state.activity.shutdown().await
        };
        match tokio::time::timeout(Duration::from_secs(5), shutdown).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => tracing::error!(
                reason = "lifecycle_failed",
                "host shutdown lifecycle boundary failed"
            ),
            Err(_) => tracing::error!(reason = "lifecycle_timeout", "host shutdown timed out"),
        }
        let _ = ratspeak_ipc::owner::remove_owner(&self.root);
        // Release the WinRT GattServiceProvider so Windows leaves no stale
        // BLE advertisement behind.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let _ =
            tokio::time::timeout(Duration::from_secs(2), crate::shutdown_ble_peer_for_exit()).await;
        release(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_over_moves_every_entry_of_a_profile() {
        let mut here = PROFILE_ENTRIES;
        let mut there = crate::recovery::PROFILE_ENTRIES;
        here.sort_unstable();
        there.sort_unstable();
        assert_eq!(here, there);
    }

    #[test]
    fn a_detail_names_folders_but_no_attachment_location_or_full_hash() {
        let root = Path::new("/data/user/0/org.ratspeak.core");
        let hash = "0123456789abcdef0123456789abcdef";
        for (raw, scrubbed) in [
            (
                format!(
                    "{}/.ratspeak/identities/{hash}/files/1700-ab12_My Photo.jpg (No space left on device)",
                    root.display()
                ),
                ".ratspeak/identities/01234567/files/<file> (No space left on device)".to_owned(),
            ),
            (
                format!(".ratspeak/identities/{hash}: the identity's key and folders are missing"),
                ".ratspeak/identities/01234567: the identity's key and folders are missing"
                    .to_owned(),
            ),
            (
                "cannot open /storage/emulated/0/My Files/x y.txt".to_owned(),
                "cannot open <path>".to_owned(),
            ),
            (
                r"C:\Users\Ada Lovelace\AppData\x.db: access denied".to_owned(),
                "<path>: access denied".to_owned(),
            ),
            (
                "open \"/a b/c\" failed (os error 2)".to_owned(),
                "open \"<path>\" failed (os error 2)".to_owned(),
            ),
            ("size 1/2 of a/b".to_owned(), "size 1/2 of a/b".to_owned()),
        ] {
            assert_eq!(scrub_paths(&raw, root), scrubbed, "{raw}");
        }
    }

    // A database a newer build wrote is told apart from other failures,
    // whether storage init or the schema step refuses it.
    #[tokio::test]
    async fn a_newer_database_is_told_apart_from_other_failures() {
        let root = tempfile::tempdir().unwrap();
        ratspeak_runtime::lxmf::initialize_storage_namespace(root.path()).unwrap();
        let pool = crate::db::init_pool(root.path()).unwrap();
        crate::db::init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute("UPDATE schema_version SET version = version + 1", [])
            .unwrap();
        drop(pool);
        let Err(error) =
            crate::init_core(root.path().into(), Arc::new(ratspeak_common::NoopEmitter)).await
        else {
            panic!("a newer database was opened");
        };
        assert!(is_newer_schema(&error), "{error}");
        assert!(!is_profile_busy(&error));

        let schema: HostError = Box::new(crate::db::NewerSchema {
            found: 2,
            supported: 1,
        });
        assert!(is_newer_schema(&schema));
        let other: HostError = Box::new(io::Error::other("disk full"));
        assert!(!is_newer_schema(&other));
    }
}
